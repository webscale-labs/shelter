//! `shl fetch`: fetching from a Shelter remote into a jj repository.
//!
//! Bookmarks take the same path as `jj git fetch`: the server's bookmarks
//! are written as Git refs `refs/remotes/<remote>/<name>` in the backing Git
//! repository, then jj-lib's `git::import_some_refs` imports them. jj-lib
//! updates the remote-tracking bookmarks (`name@remote`), tracks new ones per
//! `remotes.<name>.auto-track-bookmarks`, merges tracked ones into the local
//! bookmarks, abandons commits that became unreachable
//! (`git.abandon-unreachable-commits`) and records rewrites and synthetic
//! predecessors (`git.record-synthetic-predecessors`).
//!
//! Remote tags have no Git refs: jj-lib only imports them during a real Git
//! fetch. They are applied by hand after the bookmarks, the same way as
//! jj-lib does it, except that jj-lib's API for synthetic predecessors is
//! private, so commits rewritten on the remote are only recorded as rewrites.
//!
//! Proposal refs (`pr-N`) are only fetched when tracked
//! (`.jj/repo/shelter/proposals.toml`, see [`crate::proposals_file`]). They
//! are applied by hand too, between the bookmarks and the tags: each becomes
//! the untracked remote bookmark `pr-N@<remote>` (never a local bookmark,
//! never auto-tracked) and the Git ref `refs/remotes/<remote>/pr-N`, both
//! in the fetch's transaction under `lock_refs`. Their names are excluded
//! from the bookmark import and from the Git refs a full fetch deletes. A
//! tracked proposal the server omits was merged or closed: it is untracked.
//! A plain `shl fetch` only asks for tracked proposals when the server
//! advertises the `proposals` capability; otherwise they stay as they are.
//! `shl fetch --commit ID` gets commits that no ref shows, such as the one of a scratch run. They
//! are indexed but stay hidden, so their IDs work in every command and the log doesn't change.
//!
//! Server bookmarks with names reserved for proposal refs (`pr-N`,
//! `pr-N/...`) are skipped with a warning: they would clash with
//! `pr-N@<remote>` and its Git ref.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;

use anyhow::Context as _;
use anyhow::anyhow;
use anyhow::bail;
use futures::TryStreamExt as _;
use jj_cli::cli_util::CommandHelper;
use jj_cli::cli_util::WorkspaceCommandHelper;
use jj_cli::cli_util::start_repo_transaction;
use jj_cli::command_error::CommandError;
use jj_cli::command_error::user_error;
use jj_cli::command_error::user_error_with_message;
use jj_cli::git_util::load_git_import_options;
use jj_cli::git_util::print_git_import_stats;
use jj_cli::ui::Ui;
use jj_lib::backend::ChangeId;
use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::git;
use jj_lib::git::GitImportOptions;
use jj_lib::git::GitImportRefUpdate;
use jj_lib::git::GitImportStats;
use jj_lib::git::GitRefKind;
use jj_lib::git::GitSettings;
use jj_lib::lock::FileLock;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::op_store::RemoteRef;
use jj_lib::op_store::RemoteRefState;
use jj_lib::ref_name::RefName;
use jj_lib::ref_name::RemoteName;
use jj_lib::repo::MutableRepo;
use jj_lib::repo::Repo;
use jj_lib::revset::ResolvedRevsetExpression;
use jj_lib::revset::RevsetExpression;
use jj_lib::revset::RevsetStreamExt as _;
use jj_lib::view::View;
use shelter_proto::http::CAPABILITY_ABORT_RECORD;
use shelter_proto::http::is_valid_ref_name;
use shelter_proto::pb;
use shelter_proto::refs::is_proposal_ref_name;
use shelter_proto::refs::is_reserved_bookmark_name;
use shelter_proto::refs::proposal_number;
use shelter_proto::refs::proposal_ref_name;

use crate::RemoteArg;
use crate::client::Client;
use crate::convert;
use crate::display::human_bytes;
use crate::load_remote;
use crate::objects::FetchOutcome;
use crate::objects::GitObjects;
use crate::objects::fetch_and_import;
use crate::proposals_file::ProposalsFile;
use crate::proposals_file::TrackedProposal;
use crate::remotes;
use crate::remotes::RemoteEntry;
use crate::runtime::net;

#[derive(clap::Args, Clone, Debug)]
pub struct FetchArgs {
    #[command(flatten)]
    remote: RemoteArg,
    /// Fetch only this bookmark (exact name, can be repeated)
    #[arg(short = 'b', long = "bookmark", value_name = "NAME")]
    bookmarks: Vec<String>,
    /// Don't fetch tags
    #[arg(long)]
    no_tags: bool,
    /// Fetch only this commit, by its full ID (can be repeated)
    ///
    /// Gets commits that no bookmark has, such as the commit of a scratch CI run. The log doesn't
    /// show them, but their IDs work, e.g. in `jj restore --from`.
    #[arg(long = "commit", value_name = "COMMIT_ID", conflicts_with_all = ["bookmarks", "no_tags"])]
    commits: Vec<String>,
}

/// Which bookmarks a fetch asks for.
#[derive(Clone, Debug, Default)]
pub enum BookmarkScope {
    #[default]
    All,
    /// These exact names.
    Named(Vec<String>),
    /// No bookmark: a fetch of proposals only.
    None,
}

/// Which refs a fetch asks for.
#[derive(Clone, Debug, Default)]
pub struct FetchScope {
    pub bookmarks: BookmarkScope,
    pub skip_tags: bool,
    /// Proposal refs (`pr-N`) to fetch; every one ends up in
    /// [`Fetched::proposals`].
    pub proposals: Vec<String>,
}

pub async fn cmd_fetch(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &FetchArgs,
) -> Result<(), CommandError> {
    let mut workspace_command = command.workspace_helper(ui).await?;
    let (name, entry) = load_remote(&workspace_command, args.remote.name())?;
    if !args.commits.is_empty() {
        return fetch_commits(ui, command, &workspace_command, &entry, &args.commits).await;
    }
    let options = import_options(ui, &workspace_command)?;
    let repo_path = workspace_command.repo_path().to_owned();
    let tracked = ProposalsFile::load(&repo_path).map_err(user_error)?;
    let mut proposals: Vec<String> = tracked
        .tracked(&name)
        .iter()
        .map(TrackedProposal::ref_name)
        .collect();
    // A server without proposals would omit every requested `pr-N`, which
    // reads as "merged or closed": don't ask it, and keep them tracked.
    if !proposals.is_empty()
        && !net(entry.client().map_err(user_error)?.supports_proposals())
            .await
            .map_err(user_error)?
    {
        writeln!(
            ui.warning_default(),
            "Shelter remote {name} doesn't support proposals; not fetching the tracked proposals."
        )?;
        proposals.clear();
    }
    let scope = FetchScope {
        bookmarks: if args.bookmarks.is_empty() {
            BookmarkScope::All
        } else {
            BookmarkScope::Named(args.bookmarks.clone())
        },
        skip_tags: args.no_tags,
        proposals,
    };
    let mut tx = workspace_command.start_transaction();
    let remote = RemoteName::new(&name);
    let fetched = fetch_into(
        ui,
        tx.repo_mut(),
        &repo_path,
        remote,
        &entry,
        &scope,
        &options,
    )
    .await?;
    print_transfer(ui, &fetched.outcome)?;
    print_git_import_stats(ui, &tx, &fetched.stats)?;
    tx.finish(ui, format!("fetch from shelter remote {name}"))
        .await?;
    record_tracked_proposals(ui, &repo_path, &name, &fetched.proposals)?;
    drop(fetched.lock);
    Ok(())
}

/// Fetches the commits `ids` (hex) with their history, and indexes them without making them
/// visible.
async fn fetch_commits(
    ui: &Ui,
    command: &CommandHelper,
    workspace_command: &WorkspaceCommandHelper,
    entry: &RemoteEntry,
    ids: &[String],
) -> Result<(), CommandError> {
    let repo = workspace_command.repo();
    let id_len = repo.store().commit_id_length();
    let mut missing = Vec::new();
    for hex in ids {
        let id = CommitId::try_from_hex(hex)
            .filter(|id| id.as_bytes().len() == id_len)
            .ok_or_else(|| user_error(format!("{hex:?} is not a full commit ID")))?;
        if repo.index().has_id(&id)? {
            writeln!(ui.status(), "Commit {hex} is already here.")?;
        } else {
            missing.push(id);
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let request = pb::FetchRequest {
        haves: haves(repo.as_ref())?,
        bookmarks: vec![proposal_ref_name(1)],
        skip_tags: true,
        wants: missing.iter().map(convert::id_bytes).collect(),
        capabilities: vec![CAPABILITY_ABORT_RECORD.to_owned()],
        ..Default::default()
    };
    let client = entry.client().map_err(user_error)?;
    let objects = GitObjects::new(repo.store()).map_err(user_error)?;
    let outcome = net(fetch_and_import(&client, &objects, request))
        .await
        .map_err(user_error)?;
    let mut commits = Vec::with_capacity(missing.len());
    for id in &missing {
        let commit = repo.store().get_commit_async(id).await.map_err(|err| {
            user_error_with_message(format!("The server did not send commit {}", id.hex()), err)
        })?;
        commits.push(commit);
    }
    let mut tx = start_repo_transaction(
        repo,
        workspace_command.workspace_name(),
        command.string_args(),
    );
    tx.repo_mut()
        .index_commits(&commits)
        .await
        .map_err(user_error)?;
    tx.commit(format!(
        "fetch {} commits from {}",
        commits.len(),
        entry.url
    ))
    .await?;
    print_transfer(ui, &outcome)?;
    Ok(())
}

/// Records in the tracking file what a committed fetch saw of the requested
/// proposal refs: the new targets, and the untracking of the ones the server
/// omitted.
pub fn record_tracked_proposals(
    ui: &Ui,
    repo_path: &Path,
    remote: &str,
    proposals: &BTreeMap<String, Option<CommitId>>,
) -> Result<(), CommandError> {
    if proposals.is_empty() {
        return Ok(());
    }
    let mut file = ProposalsFile::load(repo_path).map_err(user_error)?;
    for (name, target) in proposals {
        let Some(number) = proposal_number(name) else {
            continue;
        };
        match target {
            Some(id) => file.track(remote, number, id),
            None => {
                if file.untrack(remote, number) {
                    writeln!(
                        ui.status(),
                        "Untracked proposal #{number}: {name} is gone from the server (merged or \
                         closed)."
                    )?;
                }
            }
        }
    }
    file.save(repo_path).map_err(user_error)
}

/// Import options from the user's settings, like `jj git fetch`.
pub fn import_options(
    ui: &Ui,
    workspace_command: &WorkspaceCommandHelper,
) -> Result<GitImportOptions, CommandError> {
    let settings = workspace_command.settings();
    let git_settings = GitSettings::from_settings(settings)?;
    let remote_settings = settings.remote_settings()?;
    load_git_import_options(ui, &git_settings, &remote_settings)
}

pub fn print_transfer(ui: &Ui, outcome: &FetchOutcome) -> std::io::Result<()> {
    if outcome.objects > 0 {
        writeln!(
            ui.status(),
            "Received {} commits, {} objects ({}).",
            outcome.commits.len(),
            outcome.objects,
            human_bytes(outcome.bytes)
        )?;
    }
    Ok(())
}

pub fn visible_heads(view: &View) -> Vec<CommitId> {
    view.heads().iter().cloned().collect()
}

/// Commits the client can claim to have: everything the view's refs point
/// at that is present in the index.
fn haves(repo: &dyn Repo) -> Result<Vec<bytes::Bytes>, CommandError> {
    let view = repo.view();
    let ids: HashSet<&CommitId> = itertools::chain!(
        view.all_remote_bookmarks()
            .flat_map(|(_, r)| r.target.added_ids()),
        view.all_remote_tags()
            .flat_map(|(_, r)| r.target.added_ids()),
        view.local_bookmarks().flat_map(|(_, t)| t.added_ids()),
        view.local_tags().flat_map(|(_, t)| t.added_ids()),
    )
    .collect();
    let mut haves = Vec::with_capacity(ids.len());
    for id in ids {
        if repo.index().has_id(id)? {
            haves.push(convert::id_bytes(id));
        }
    }
    Ok(haves)
}

/// The server's bookmarks as commit IDs. Server views only hold resolved
/// targets, so anything else is a protocol error. With `requested`, other
/// names are ignored. Bookmarks with names reserved for proposal refs are
/// left out and listed in `reserved`.
fn server_bookmarks<'a>(
    refs: &'a [pb::Ref],
    requested: Option<&HashSet<&str>>,
    id_len: usize,
    reserved: &mut Vec<&'a str>,
) -> anyhow::Result<BTreeMap<&'a str, CommitId>> {
    let mut bookmarks = BTreeMap::new();
    for r in refs {
        if !is_valid_ref_name(&r.name) {
            bail!("the server sent an invalid bookmark name {:?}", r.name);
        }
        if requested.is_some_and(|requested| !requested.contains(r.name.as_str())) {
            continue;
        }
        // A bookmark `pr-N` or `pr-N/...` (from before the reservation, or
        // from a server that doesn't reserve them) would collide with
        // `pr-N@<remote>` and its Git ref.
        if is_reserved_bookmark_name(&r.name) {
            reserved.push(&r.name);
            continue;
        }
        let target = convert::ref_target_from_pb(r.target.as_ref(), id_len)?;
        let Some(id) = target.as_normal() else {
            bail!(
                "the server sent bookmark {:?} without a resolved target",
                r.name
            );
        };
        if bookmarks.insert(r.name.as_str(), id.clone()).is_some() {
            bail!("the server sent bookmark {:?} twice", r.name);
        }
    }
    Ok(bookmarks)
}

/// The server's targets of the `requested` proposal refs (`None` = absent,
/// i.e. deleted).
fn server_proposals(
    refs: &[pb::Ref],
    requested: &[String],
    id_len: usize,
) -> anyhow::Result<BTreeMap<String, Option<CommitId>>> {
    let mut proposals: BTreeMap<String, Option<CommitId>> =
        requested.iter().map(|name| (name.clone(), None)).collect();
    for r in refs {
        let Some(slot) = proposals.get_mut(&r.name) else {
            bail!(
                "the server sent proposal {:?}, which wasn't requested",
                r.name
            );
        };
        let target = convert::ref_target_from_pb(r.target.as_ref(), id_len)?;
        let Some(id) = target.as_normal() else {
            bail!(
                "the server sent proposal {:?} without a resolved target",
                r.name
            );
        };
        if slot.replace(id.clone()).is_some() {
            bail!("the server sent proposal {:?} twice", r.name);
        }
    }
    Ok(proposals)
}

/// Makes `refs/remotes/<remote>/*` match `bookmarks` (only the `requested`
/// names, if given). Proposal refs (`pr-N`) are left alone. Deletions go
/// first so that `a` can turn into `a/b`.
fn write_bookmark_refs(
    git_repo: &gix::Repository,
    remote: &RemoteName,
    bookmarks: &BTreeMap<&str, CommitId>,
    requested: Option<&HashSet<&str>>,
) -> anyhow::Result<()> {
    use gix::refs::Target;
    use gix::refs::transaction::Change;
    use gix::refs::transaction::LogChange;
    use gix::refs::transaction::PreviousValue;
    use gix::refs::transaction::RefEdit;
    use gix::refs::transaction::RefLog;

    let prefix = format!("refs/remotes/{}/", remote.as_str());
    let mut current: HashMap<String, Target> = HashMap::new();
    for reference in git_repo.references()?.prefixed(prefix.as_str())? {
        let reference = reference.map_err(|err| anyhow!(err))?;
        let Ok(full_name) = std::str::from_utf8(reference.name().as_bstr()) else {
            continue;
        };
        let name = &full_name[prefix.len()..];
        if name == "HEAD"
            || is_proposal_ref_name(name)
            || requested.is_some_and(|requested| !requested.contains(name))
        {
            continue;
        }
        current.insert(name.to_owned(), reference.target().into_owned());
    }
    let full_name = |name: &str| -> anyhow::Result<gix::refs::FullName> {
        Ok(format!("{prefix}{name}").try_into()?)
    };
    let deletions = current
        .keys()
        .filter(|name| !bookmarks.contains_key(name.as_str()))
        .map(|name| {
            Ok(RefEdit {
                change: Change::Delete {
                    expected: PreviousValue::Any,
                    log: RefLog::AndReference,
                },
                name: full_name(name)?,
                deref: false,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut updates = Vec::new();
    for (&name, id) in bookmarks {
        let oid = gix::ObjectId::try_from(id.as_bytes())?;
        if current.get(name) == Some(&Target::Object(oid)) {
            continue;
        }
        updates.push(RefEdit {
            change: Change::Update {
                log: LogChange {
                    mode: RefLog::AndReference,
                    force_create_reflog: false,
                    message: "shl fetch".into(),
                },
                expected: PreviousValue::Any,
                new: Target::Object(oid),
            },
            name: full_name(name)?,
            deref: false,
        });
    }
    for edits in [deletions, updates] {
        if !edits.is_empty() {
            git_repo
                .edit_references(edits)
                .with_context(|| format!("failed to update the Git refs {prefix}*"))?;
        }
    }
    Ok(())
}

pub struct Fetched {
    pub stats: GitImportStats,
    pub outcome: FetchOutcome,
    /// Every requested proposal ref with its server target (`None` = gone);
    /// record it with [`record_tracked_proposals`] once the transaction is
    /// committed.
    pub proposals: BTreeMap<String, Option<CommitId>>,
    /// Shelter's ref lock. Hold it until the transaction is committed.
    pub lock: FileLock,
}

/// Fetches from `entry` and applies the server's view to `mut_repo` of the
/// repository at `repo_path`. Server bookmarks with names reserved for
/// proposal refs are skipped with a warning.
pub async fn fetch_into(
    ui: &Ui,
    mut_repo: &mut MutableRepo,
    repo_path: &Path,
    remote: &RemoteName,
    entry: &RemoteEntry,
    scope: &FetchScope,
    options: &GitImportOptions,
) -> Result<Fetched, CommandError> {
    let client: Client = entry.client().map_err(user_error)?;
    let objects = GitObjects::new(mut_repo.store()).map_err(user_error)?;
    let request = pb::FetchRequest {
        haves: haves(mut_repo)?,
        bookmarks: match &scope.bookmarks {
            BookmarkScope::All => vec![],
            BookmarkScope::Named(names) => names.clone(),
            // No bookmark has a proposal ref's name, so naming one asks for
            // a partial view without bookmarks.
            BookmarkScope::None => vec![proposal_ref_name(1)],
        },
        skip_tags: scope.skip_tags,
        wants: vec![],
        capabilities: vec![CAPABILITY_ABORT_RECORD.to_owned()],
        proposals: scope.proposals.clone(),
    };
    let mut outcome = net(fetch_and_import(&client, &objects, request))
        .await
        .map_err(user_error)?;

    let id_len = mut_repo.store().commit_id_length();
    let view = outcome.header.view.take().unwrap_or_default();
    let requested: Option<HashSet<&str>> = match &scope.bookmarks {
        BookmarkScope::All => None,
        BookmarkScope::Named(names) => outcome
            .header
            .partial
            .then(|| names.iter().map(String::as_str).collect()),
        BookmarkScope::None => Some(HashSet::new()),
    };
    let mut reserved = vec![];
    let bookmarks = server_bookmarks(&view.bookmarks, requested.as_ref(), id_len, &mut reserved)
        .map_err(user_error)?;
    for name in reserved {
        writeln!(
            ui.warning_default(),
            "Ignoring bookmark {}: the name is reserved for proposal refs",
            RefName::new(name).to_remote_symbol(remote)
        )?;
    }
    let proposals =
        server_proposals(&view.proposals, &scope.proposals, id_len).map_err(user_error)?;
    let git_repo = git::get_git_repo(mut_repo.store())?;
    let sent = itertools::chain(
        bookmarks.iter().map(|(&name, id)| (name, id)),
        proposals
            .iter()
            .filter_map(|(name, id)| Some((name.as_str(), id.as_ref()?))),
    );
    for (name, id) in sent {
        let is_commit = git_repo
            .find_header(gix::ObjectId::try_from(id.as_bytes()).map_err(user_error)?)
            .is_ok_and(|header| header.kind() == gix::object::Kind::Commit);
        if !is_commit {
            return Err(user_error(format!(
                "{} points to commit {} which the server did not send",
                RefName::new(name).to_remote_symbol(remote),
                id.hex()
            )));
        }
    }

    let lock = remotes::lock_refs(repo_path)?;
    mut_repo.ensure_remote(remote);
    let old_visible_heads = visible_heads(mut_repo.view());
    write_bookmark_refs(&git_repo, remote, &bookmarks, requested.as_ref()).map_err(user_error)?;
    // Bookmarks first: their abandonment then still pins the old proposal and
    // tag targets, which the imports below abandon themselves.
    let mut stats = git::import_some_refs(mut_repo, options, |kind, symbol| {
        kind == GitRefKind::Bookmark
            && symbol.remote == remote
            && !is_proposal_ref_name(symbol.name.as_str())
            && requested
                .as_ref()
                .is_none_or(|requested| requested.contains(symbol.name.as_str()))
    })
    .await?;
    let new_bookmark_heads: Vec<CommitId> = stats
        .changed_remote_bookmarks
        .iter()
        .flat_map(|update| update.new_target.added_ids().cloned())
        .collect();
    let proposal_stats = import_proposals(
        mut_repo,
        remote,
        &proposals,
        options,
        old_visible_heads,
        &new_bookmark_heads,
        &[],
    )
    .await?;
    merge_import_stats(&mut stats, proposal_stats);
    if !scope.skip_tags {
        let changed_tags =
            diff_tags(remote, mut_repo.view(), &view.tags, id_len).map_err(user_error)?;
        let old_visible_heads = visible_heads(mut_repo.view());
        let (abandoned, rewritten) = import_remote_refs(
            mut_repo,
            &changed_tags,
            HandImported::Tag,
            options,
            old_visible_heads,
            &[],
            &[],
        )
        .await?;
        stats.abandoned_commits.extend(abandoned);
        stats.rewritten_commit_ids.extend(rewritten);
        stats.changed_remote_tags = changed_tags;
    }
    Ok(Fetched {
        stats,
        outcome,
        proposals,
        lock,
    })
}

pub fn merge_import_stats(stats: &mut GitImportStats, proposals: GitImportStats) {
    stats.abandoned_commits.extend(proposals.abandoned_commits);
    stats
        .rewritten_commit_ids
        .extend(proposals.rewritten_commit_ids);
    stats
        .changed_remote_bookmarks
        .extend(proposals.changed_remote_bookmarks);
    stats
        .changed_remote_bookmarks
        .sort_unstable_by(|a, b| a.symbol.cmp(&b.symbol));
    stats
        .abandoned_commits
        .retain(|commit| !stats.rewritten_commit_ids.contains(commit.id()));
}

/// Sets the remote-tracking proposal refs `pr-N@<remote>` to `targets`
/// (`None` removes one), untracked (`RemoteRefState::New`, never merged into
/// a local bookmark), and mirrors them as the Git refs
/// `refs/remotes/<remote>/pr-N`. Commits only the old targets reached are
/// abandoned (`git.abandon-unreachable-commits`), and commits rewritten on
/// the server are recorded as rewrites, so `@` and other local descendants
/// are rebased onto the new versions. `old_visible_heads` are the visible
/// heads before the operation changed any ref, `other_new_heads` the new
/// targets of the other refs it changed: a proposal commit that reappears
/// there (e.g. merged into its target bookmark) counts as rewritten too.
/// Commits `kept_heads` reach are never abandoned. The caller holds
/// `lock_refs`. Returns the changes, abandoned and rewritten commits as
/// import stats.
pub async fn import_proposals(
    mut_repo: &mut MutableRepo,
    remote: &RemoteName,
    targets: &BTreeMap<String, Option<CommitId>>,
    options: &GitImportOptions,
    old_visible_heads: Vec<CommitId>,
    other_new_heads: &[CommitId],
    kept_heads: &[CommitId],
) -> Result<GitImportStats, CommandError> {
    let mut changes = Vec::new();
    for (name, target) in targets {
        let symbol = RefName::new(name).to_remote_symbol(remote);
        let old = mut_repo.view().get_remote_bookmark(symbol);
        let new_target = RefTarget::resolved(target.clone());
        if old.target != new_target {
            changes.push(GitImportRefUpdate::new(
                symbol.to_owned(),
                old.clone(),
                new_target,
            ));
        }
    }
    if changes.is_empty() {
        return Ok(GitImportStats::default());
    }
    let (abandoned_commits, rewritten_commit_ids) = import_remote_refs(
        mut_repo,
        &changes,
        HandImported::Proposal,
        options,
        old_visible_heads,
        other_new_heads,
        kept_heads,
    )
    .await?;
    let changed: HashSet<&RefName> = changes
        .iter()
        .map(|update| update.symbol.name.as_ref())
        .collect();
    remotes::export_remote_bookmarks(mut_repo, remote, |name| changed.contains(name))?;
    Ok(GitImportStats {
        abandoned_commits,
        rewritten_commit_ids,
        changed_remote_bookmarks: changes,
        ..GitImportStats::default()
    })
}

fn diff_tags(
    remote: &RemoteName,
    view: &View,
    server: &[pb::Ref],
    id_len: usize,
) -> anyhow::Result<Vec<GitImportRefUpdate>> {
    let mut old: BTreeMap<&str, &RemoteRef> = view
        .remote_tags(remote)
        .map(|(name, r)| (name.as_str(), r))
        .collect();
    let mut updates = Vec::new();
    for r in server {
        let new_target = convert::ref_target_from_pb(r.target.as_ref(), id_len)?;
        let old_ref = old
            .remove(r.name.as_str())
            .unwrap_or_else(|| RemoteRef::absent_ref());
        if old_ref.target != new_target {
            let symbol = RefName::new(&r.name).to_remote_symbol(remote).to_owned();
            updates.push(GitImportRefUpdate::new(symbol, old_ref.clone(), new_target));
        }
    }
    for (name, old_ref) in old {
        if old_ref.is_present() {
            let symbol = RefName::new(name).to_remote_symbol(remote).to_owned();
            updates.push(GitImportRefUpdate::new(
                symbol,
                old_ref.clone(),
                RefTarget::absent(),
            ));
        }
    }
    updates.sort_unstable_by(|a, b| a.symbol.cmp(&b.symbol));
    Ok(updates)
}

/// The remote refs Shelter imports by hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HandImported {
    /// Remote tags; new ones are tracked and merged into local tags.
    Tag,
    /// Proposal refs `pr-N`, remote bookmarks that are never tracked.
    Proposal,
}

/// Applies remote ref changes like jj-lib's `git::import_refs`.
/// `old_visible_heads` are the visible heads before the refs changed;
/// commits of `other_new_heads` (new targets of refs changed beforehand)
/// may replace old commits too, and commits `kept_heads` reach are never
/// abandoned. Returns the abandoned commits and the rewritten commit IDs.
async fn import_remote_refs(
    mut_repo: &mut MutableRepo,
    changes: &[GitImportRefUpdate],
    kind: HandImported,
    options: &GitImportOptions,
    old_visible_heads: Vec<CommitId>,
    other_new_heads: &[CommitId],
    kept_heads: &[CommitId],
) -> Result<(Vec<Commit>, HashSet<CommitId>), CommandError> {
    let mut old_referenced_heads = Vec::new();
    let mut new_referenced_heads = other_new_heads.to_vec();
    for update in changes {
        old_referenced_heads.extend(update.old_remote_ref.target.added_ids().cloned());
        new_referenced_heads.extend(update.new_target.added_ids().cloned());
    }

    let mut head_commits = Vec::new();
    for update in changes {
        for id in update.new_target.added_ids() {
            let commit = mut_repo.store().get_commit_async(id).await.map_err(|err| {
                user_error(format!(
                    "{} points to commit {} which the server did not send: {err}",
                    update.symbol,
                    id.hex()
                ))
            })?;
            head_commits.push(commit);
        }
    }
    mut_repo.add_heads(&head_commits).await?;

    for update in changes {
        let symbol = update.symbol.as_ref();
        match kind {
            HandImported::Tag => {
                let base_target = update.old_remote_ref.tracked_target();
                let state = if &update.old_remote_ref != RemoteRef::absent_ref() {
                    update.old_remote_ref.state
                } else {
                    RemoteRefState::Tracked
                };
                let new_remote_ref = RemoteRef {
                    target: update.new_target.clone(),
                    state,
                };
                if new_remote_ref.is_tracked() {
                    mut_repo
                        .merge_local_tag(symbol.name, base_target, &new_remote_ref.target)
                        .await?;
                }
                mut_repo.set_remote_tag(symbol, new_remote_ref);
            }
            HandImported::Proposal => {
                let new_remote_ref = if update.new_target.is_absent() {
                    RemoteRef::absent()
                } else {
                    RemoteRef {
                        target: update.new_target.clone(),
                        state: RemoteRefState::New,
                    }
                };
                mut_repo.set_remote_bookmark(symbol, new_remote_ref);
            }
        }
    }

    let any_old_referenced = !old_referenced_heads.is_empty();
    let any_new_referenced = !new_referenced_heads.is_empty();
    let old_visible_heads = RevsetExpression::commits(old_visible_heads);
    let old_referenced_heads = RevsetExpression::commits(old_referenced_heads);
    let new_referenced_heads = RevsetExpression::commits(new_referenced_heads);
    let mut abandoned_commits = if options.abandon_unreachable_commits && any_old_referenced {
        abandon_unreachable_commits(mut_repo, &old_referenced_heads, kept_heads).await?
    } else {
        vec![]
    };
    let rewritten_commit_ids = if options.record_synthetic_predecessors && any_new_referenced {
        record_rewrites(
            mut_repo,
            &old_visible_heads,
            &old_referenced_heads,
            &new_referenced_heads,
            options.abandon_unreachable_commits,
        )
        .await?
    } else {
        HashSet::new()
    };
    abandoned_commits.retain(|commit| !rewritten_commit_ids.contains(commit.id()));
    Ok((abandoned_commits, rewritten_commit_ids))
}

/// Commits referenced by local bookmarks or tags.
fn pinned_commit_ids(view: &View) -> Vec<CommitId> {
    itertools::chain(view.local_bookmarks(), view.local_tags())
        .flat_map(|(_, target)| target.added_ids())
        .cloned()
        .collect()
}

/// Commits referenced by untracked remote bookmarks/tags, including hidden
/// ones.
fn remotely_pinned_commit_ids(view: &View) -> Vec<CommitId> {
    itertools::chain(view.all_remote_bookmarks(), view.all_remote_tags())
        .filter(|(_, remote_ref)| !remote_ref.is_tracked())
        .flat_map(|(_, remote_ref)| remote_ref.target.added_ids())
        .cloned()
        .collect()
}

/// Abandons commits that were only reachable from old remote ref targets
/// (and not from `kept_heads`).
async fn abandon_unreachable_commits(
    mut_repo: &mut MutableRepo,
    hidable_heads: &Arc<ResolvedRevsetExpression>,
    kept_heads: &[CommitId],
) -> Result<Vec<Commit>, CommandError> {
    let pinned_expression = RevsetExpression::union_all(&[
        RevsetExpression::commits(pinned_commit_ids(mut_repo.view())),
        RevsetExpression::commits(remotely_pinned_commit_ids(mut_repo.view()))
            .intersection(&RevsetExpression::visible_heads().ancestors()),
        RevsetExpression::commits(kept_heads.to_vec()),
        RevsetExpression::root(),
    ]);
    let abandoned_expression = pinned_expression
        .range(hidable_heads)
        .intersection(&RevsetExpression::visible_heads().ancestors());
    let abandoned_commits: Vec<Commit> = abandoned_expression
        .evaluate(mut_repo)?
        .stream()
        .commits(mut_repo.store())
        .try_collect()
        .await?;
    for commit in &abandoned_commits {
        mut_repo.record_abandoned_commit(commit);
    }
    Ok(abandoned_commits)
}

/// Maps old commits to the fetched commits that replaced them (matched by
/// change ID) like jj-lib's `record_synthetic_predecessors`, so descendants
/// are rebased onto the new versions. Rewrites are only recorded when
/// `rewrite_commits` (`git.abandon-unreachable-commits`) is set. Returns the
/// old commit IDs that have been mapped.
async fn record_rewrites(
    mut_repo: &mut MutableRepo,
    old_visible_heads: &Arc<ResolvedRevsetExpression>,
    old_referenced_heads: &Arc<ResolvedRevsetExpression>,
    new_referenced_heads: &Arc<ResolvedRevsetExpression>,
    rewrite_commits: bool,
) -> Result<HashSet<CommitId>, CommandError> {
    async fn change_map(
        mut_repo: &MutableRepo,
        expression: Arc<ResolvedRevsetExpression>,
    ) -> Result<HashMap<ChangeId, Vec<CommitId>>, CommandError> {
        let mut map: HashMap<ChangeId, Vec<CommitId>> = HashMap::new();
        let revset = expression.evaluate(mut_repo)?;
        let mut stream = revset.commit_change_ids();
        while let Some((commit_id, change_id)) = stream.try_next().await? {
            map.entry(change_id).or_default().push(commit_id);
        }
        Ok(map)
    }
    if !rewrite_commits {
        return Ok(HashSet::new());
    }
    let old_referenced =
        change_map(mut_repo, new_referenced_heads.range(old_referenced_heads)).await?;
    let new_referenced =
        change_map(mut_repo, old_visible_heads.range(new_referenced_heads)).await?;
    // Previously abandoned commits shouldn't be rewritten again.
    let rewritable: HashSet<CommitId> = new_referenced_heads
        .range(old_referenced_heads)
        .intersection(&old_visible_heads.ancestors())
        .evaluate(mut_repo)?
        .stream()
        .try_collect()
        .await?;
    let mut rewritten = HashSet::new();
    for (change_id, new_commit_ids) in &new_referenced {
        let Some(old_commit_ids) = old_referenced.get(change_id) else {
            continue;
        };
        let sources = old_commit_ids.iter().filter(|id| rewritable.contains(id));
        if let [new_commit_id] = new_commit_ids.as_slice() {
            for old_commit_id in sources {
                mut_repo.set_rewritten_commit(old_commit_id.clone(), new_commit_id.clone());
                rewritten.insert(old_commit_id.clone());
            }
        } else {
            for old_commit_id in sources {
                mut_repo
                    .set_divergent_rewrite(old_commit_id.clone(), new_commit_ids.iter().cloned());
                rewritten.insert(old_commit_id.clone());
            }
        }
    }
    Ok(rewritten)
}
