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
//! Proposal refs (`pr-N`) are only fetched when tracked, which means that the
//! view has them ([`remotes::tracked_proposals`]). They are applied by hand
//! too, between the bookmarks and the tags: each becomes the untracked remote
//! bookmark `pr-N@<remote>` (never a local bookmark, never auto-tracked) and
//! the Git ref `refs/remotes/<remote>/pr-N`, both in the fetch's transaction
//! under `lock_refs`. Their names are excluded from the bookmark import and
//! from the Git refs a full fetch deletes. A tracked proposal the server omits
//! was merged or closed: it is untracked, and unless it was merged, its
//! commits stay. A plain `shl fetch` only asks for tracked proposals when the
//! server advertises the `proposals` capability; otherwise they stay as they
//! are.
//!
//! The network comes first ([`download`]). The answer is then applied to the
//! repository as it is by then, under `lock_refs` ([`fetch`]). If another
//! command has applied a newer state of the server meanwhile, the fetch asks
//! again, since an older state would move refs back.
//!
//! A server that was restored from a backup has lost what came after it, and
//! this repository may be the last one that has it. So the remote-tracking refs
//! first go back to where the server had them in the backup ([`rewind`]). What
//! the server has now is then merged into the local bookmarks as usual: they
//! are ahead of it, or in conflict with what others pushed since.
//!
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
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use anyhow::anyhow;
use anyhow::bail;
use futures::TryStreamExt as _;
use itertools::Itertools as _;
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
use jj_lib::ref_name::RefNameBuf;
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
use shelter_proto::refs::find_ref;
use shelter_proto::refs::is_proposal_ref_name;
use shelter_proto::refs::is_reserved_bookmark_name;
use shelter_proto::refs::proposal_number;
use shelter_proto::refs::proposal_ref_name;
use shelter_proto::rest::ProposalDetail;
use shelter_proto::rest::ProposalState;

use crate::RemoteArg;
use crate::client::is_server_error;
use crate::client::is_unauthorized;
use crate::convert;
use crate::display::human_bytes;
use crate::fsutil;
use crate::load_remote;
use crate::objects::FetchOutcome;
use crate::objects::GitObjects;
use crate::objects::fetch_and_import;
use crate::refuse_unintegrated;
use crate::remotes;
use crate::remotes::EarlierEntry;
use crate::remotes::Next;
use crate::remotes::RemoteEntry;
use crate::runtime::{ask, net};
use crate::trunk;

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
    /// Numbers of the proposals whose refs (`pr-N`) to fetch.
    pub proposals: Vec<u64>,
    /// Whether to track the proposals that aren't. Otherwise, one that another
    /// command has untracked meanwhile stays so.
    pub track_proposals: bool,
}

pub async fn cmd_fetch(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &FetchArgs,
) -> Result<(), CommandError> {
    refuse_unintegrated(command)?;
    let workspace_command = command.workspace_helper(ui).await?;
    let (name, mut entry) = load_remote(&workspace_command, args.remote.name())?;
    if !args.commits.is_empty() {
        return fetch_commits(
            ui,
            command,
            &workspace_command,
            &name,
            &entry,
            &args.commits,
        )
        .await;
    }
    let repo_path = workspace_command.repo_path();
    remotes::refresh_entry(ui, command, repo_path, &name, &mut entry, Next::Read).await?;
    let options = import_options(ui, &workspace_command)?;
    let remote = RemoteName::new(&name);
    let view = workspace_command.repo().view();
    let mut proposals: Vec<u64> = remotes::tracked_proposals(view, remote)
        .into_keys()
        .collect();
    // A server without proposals would omit every requested `pr-N`, which
    // reads as "merged or closed": don't ask it, and keep them tracked.
    if !proposals.is_empty()
        && !ask(entry.client().map_err(user_error)?.supports_proposals()).await?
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
        track_proposals: false,
    };
    let (download, mut workspace_command, lock) =
        fetch(ui, command, &workspace_command, &name, &entry, &scope).await?;
    let missing = missing_bookmarks(
        workspace_command.repo().view(),
        remote,
        &args.bookmarks,
        &download,
    );
    let mut tx = workspace_command.start_transaction();
    let applied = apply(ui, tx.repo_mut(), remote, &download, &scope, options).await?;
    print_transfer(ui, &download.outcome)?;
    print_git_import_stats(ui, &tx, &applied.stats)?;
    if !missing.is_empty() {
        writeln!(
            ui.warning_default(),
            "Shelter remote {name} has no bookmark {}",
            missing.iter().map(|name| name.as_symbol()).join(", ")
        )?;
    }
    tx.finish(ui, format!("fetch from shelter remote {name}"))
        .await?;
    download.record(&workspace_command, &name)?;
    drop(lock);
    print_untracked(ui, &applied)?;
    trunk::set_if_missing(
        ui,
        command,
        &workspace_command,
        &name,
        &entry.default_bookmark,
    )
    .await
}

/// The `requested` bookmarks that neither the server has, nor `remote` had
/// here.
fn missing_bookmarks(
    view: &View,
    remote: &RemoteName,
    requested: &[String],
    download: &Download,
) -> Vec<RefNameBuf> {
    let sent: HashSet<&str> = (download.view.bookmarks.iter())
        .map(|bookmark| bookmark.name.as_str())
        .collect();
    requested
        .iter()
        .map(|name| RefNameBuf::from(name.as_str()))
        .filter(|name| {
            !sent.contains(name.as_str())
                && view
                    .get_remote_bookmark(name.to_remote_symbol(remote))
                    .is_absent()
        })
        .collect()
}

/// Says what became of the tracked proposals that the server no longer has.
fn print_untracked(ui: &Ui, applied: &Applied) -> std::io::Result<()> {
    for (number, end) in &applied.untracked {
        let what = match end {
            ProposalEnd::Merged => "it was merged",
            ProposalEnd::Closed => "it was closed. Its commits stay here",
            ProposalEnd::Unknown => "the server no longer has it. Its commits stay here",
        };
        writeln!(ui.status(), "Untracked proposal #{number}: {what}.")?;
    }
    Ok(())
}

/// The bookmarks to ask for to get a partial view without any: none has the
/// name of a proposal ref.
fn no_bookmarks() -> Vec<String> {
    vec![proposal_ref_name(1)]
}

/// Fetches the commits `ids` (hex) with their history, and indexes them without making them
/// visible.
async fn fetch_commits(
    ui: &Ui,
    command: &CommandHelper,
    workspace_command: &WorkspaceCommandHelper,
    remote_name: &str,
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
        bookmarks: no_bookmarks(),
        skip_tags: true,
        wants: missing.iter().map(convert::id_bytes).collect(),
        capabilities: vec![CAPABILITY_ABORT_RECORD.to_owned()],
        ..Default::default()
    };
    let outcome = receive(workspace_command, remote_name, entry, request).await?;
    let workspace_command = command.workspace_helper_no_snapshot(ui).await?;
    let repo = workspace_command.repo();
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

/// Commits the client can claim to have.
struct Haves {
    all: Vec<bytes::Bytes>,
    /// Those whose whole history is here. The others are above the cut of a
    /// shallow clone of Git.
    complete: Vec<bytes::Bytes>,
}

/// Everything the view's refs point at that is present in the index, and what
/// was `received` before a fetch failed.
async fn haves(
    repo: &dyn Repo,
    objects: &GitObjects,
    received: Vec<CommitId>,
) -> Result<Haves, CommandError> {
    let view = repo.view();
    let index = repo.index();
    let ids: HashSet<&CommitId> = itertools::chain!(
        view.all_remote_bookmarks()
            .flat_map(|(_, r)| r.target.added_ids()),
        view.all_remote_tags()
            .flat_map(|(_, r)| r.target.added_ids()),
        view.local_bookmarks().flat_map(|(_, t)| t.added_ids()),
        view.local_tags().flat_map(|(_, t)| t.added_ids()),
    )
    .collect();
    let mut roots = vec![];
    for root in objects.shallow_roots().map_err(user_error)? {
        let root = CommitId::from_bytes(root.as_bytes());
        if index.has_id(&root)? {
            roots.push(root);
        }
    }
    let mut haves = Haves {
        all: Vec::with_capacity(ids.len()),
        complete: vec![],
    };
    'ids: for id in ids {
        if !index.has_id(id)? {
            continue;
        }
        haves.all.push(convert::id_bytes(id));
        for root in &roots {
            if index.is_ancestor(root, id).await? {
                continue 'ids;
            }
        }
        haves.complete.push(convert::id_bytes(id));
    }
    let received = received.iter().filter(|id| objects.is_kept(id));
    haves.all.extend(received.map(convert::id_bytes));
    if roots.is_empty() {
        haves.complete.clone_from(&haves.all);
    }
    Ok(haves)
}

/// The heads of what arrived from remote `remote_name` in fetches that failed
/// since the last complete one, one hex ID per line.
fn received_path(repo_path: &Path, remote_name: &str) -> PathBuf {
    repo_path.join("shelter").join("received").join(remote_name)
}

/// Fetches what `request` asks for into the object database, without what is
/// here already. After a failure, the next call goes on from what arrived.
async fn receive(
    workspace_command: &WorkspaceCommandHelper,
    remote_name: &str,
    entry: &RemoteEntry,
    mut request: pb::FetchRequest,
) -> Result<FetchOutcome, CommandError> {
    let repo = workspace_command.repo().as_ref();
    let client = entry.client().map_err(user_error)?;
    let objects = GitObjects::new(repo.store()).map_err(user_error)?;
    let path = received_path(workspace_command.repo_path(), remote_name);
    let received = fsutil::read_if_exists(&path)
        .map_err(user_error)?
        .unwrap_or_default();
    let ids = received.lines().filter_map(CommitId::try_from_hex);
    let haves = haves(repo, &objects, ids.collect()).await?;
    request.haves = haves.all;
    let result = net(fetch_and_import(
        &client,
        &objects,
        request,
        &haves.complete,
    ))
    .await;
    match result {
        Ok(outcome) => Ok(outcome),
        Err(failure) => {
            if !failure.received.is_empty() {
                let ids = failure.received.iter().map(|id| id.hex() + "\n");
                let received: String = std::iter::once(received).chain(ids).collect();
                fsutil::write_atomic(&path, received.as_bytes()).map_err(user_error)?;
            }
            Err(user_error(failure.error))
        }
    }
}

/// The commit that `kind` `r` of the server points to. Its views only hold
/// resolved targets, so anything else is a protocol error.
fn resolved_target(kind: &str, r: &pb::Ref, id_len: usize) -> anyhow::Result<CommitId> {
    let target = convert::ref_target_from_pb(r.target.as_ref(), id_len)?;
    let Some(id) = target.as_normal() else {
        bail!(
            "the server sent {kind} {:?} without a resolved target",
            r.name
        );
    };
    Ok(id.clone())
}

/// The server's bookmarks. With `requested`, other names are ignored.
/// Bookmarks with names reserved for proposal refs are left out and listed in
/// `reserved`.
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
        // It would collide with `pr-N@<remote>` and its Git ref.
        if is_reserved_bookmark_name(&r.name) {
            reserved.push(&r.name);
            continue;
        }
        let id = resolved_target("bookmark", r, id_len)?;
        if bookmarks.insert(r.name.as_str(), id).is_some() {
            bail!("the server sent bookmark {:?} twice", r.name);
        }
    }
    Ok(bookmarks)
}

/// The server's targets of the `requested` proposals (`None` = absent, i.e.
/// deleted).
fn server_proposals(
    refs: &[pb::Ref],
    requested: &[u64],
    id_len: usize,
) -> anyhow::Result<BTreeMap<u64, Option<CommitId>>> {
    let mut proposals: BTreeMap<u64, Option<CommitId>> =
        requested.iter().map(|number| (*number, None)).collect();
    for r in refs {
        let number = proposal_number(&r.name);
        let Some(slot) = number.and_then(|number| proposals.get_mut(&number)) else {
            bail!(
                "the server sent proposal {:?}, which wasn't requested",
                r.name
            );
        };
        if slot
            .replace(resolved_target("proposal", r, id_len)?)
            .is_some()
        {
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
        .iter()
        .filter(|(name, _)| !bookmarks.contains_key(name.as_str()))
        .map(|(name, target)| {
            Ok(RefEdit {
                change: Change::Delete {
                    expected: PreviousValue::MustExistAndMatch(target.clone()),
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
        let expected = match current.get(name) {
            Some(target) if *target == Target::Object(oid) => continue,
            Some(target) => PreviousValue::MustExistAndMatch(target.clone()),
            None => PreviousValue::MustNotExist,
        };
        updates.push(RefEdit {
            change: Change::Update {
                log: LogChange {
                    mode: RefLog::AndReference,
                    force_create_reflog: false,
                    message: "shl fetch".into(),
                },
                expected,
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

/// What became of a proposal that the server no longer has a ref of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProposalEnd {
    Merged,
    Closed,
    Unknown,
}

/// The answer of the server to a [`FetchScope`], whose objects are here.
pub struct Download {
    pub outcome: FetchOutcome,
    view: pb::View,
    /// How the requested proposals that the view lacks ended.
    ended: BTreeMap<u64, ProposalEnd>,
    /// Where merges put the changes of proposals that moved or ended.
    landed: Landed,
    default_bookmark: String,
    lost: Option<Lost>,
}

/// For each merged change, the commits that its merge groups left on the target
/// bookmarks: the last one of a rebased group, or the squashed commit.
pub type Landed = HashMap<ChangeId, Vec<CommitId>>;

/// What an import of remote refs goes by, besides the refs.
#[derive(Clone, Copy)]
pub struct Import<'a> {
    pub options: &'a GitImportOptions,
    /// The visible heads before the operation changed any ref.
    pub old_visible_heads: &'a [CommitId],
    /// What it imported beforehand. What that replaced stays replaced, and for
    /// proposals its commits count as new versions too.
    pub earlier: Option<&'a Imported>,
    /// These and their ancestors stay.
    pub kept_heads: &'a [CommitId],
    /// What is on a commit of one of these changes, and has no new version of it
    /// to go to, moves onto where the change landed. If that isn't here, the
    /// commit stays.
    pub landed: Option<&'a Landed>,
    /// Of the versions of a change on several bookmarks, the one on this is
    /// preferred.
    pub default_bookmark: Option<&'a str>,
    /// The heads of the proposals once the import is done, also of closed ones.
    pub proposal_heads: &'a [CommitId],
}

impl<'a> Import<'a> {
    pub fn new(options: &'a GitImportOptions, old_visible_heads: &'a [CommitId]) -> Self {
        Self {
            options,
            old_visible_heads,
            earlier: None,
            kept_heads: &[],
            landed: None,
            default_bookmark: None,
            proposal_heads: &[],
        }
    }
}

/// What an import did.
#[derive(Default)]
pub struct Imported {
    pub stats: GitImportStats,
    /// The commits that have a new version, or that a merge squashed.
    replaced: HashSet<CommitId>,
    /// The commits with a new version that local work doesn't follow.
    stayed: Vec<CommitId>,
}

impl Imported {
    fn add(&mut self, other: Self) {
        let stats = &mut self.stats;
        let more = other.stats;
        stats.abandoned_commits.extend(more.abandoned_commits);
        stats.rewritten_commit_ids.extend(more.rewritten_commit_ids);
        stats
            .abandoned_commits
            .retain(|commit| !stats.rewritten_commit_ids.contains(commit.id()));
        stats
            .changed_remote_bookmarks
            .extend(more.changed_remote_bookmarks);
        stats
            .changed_remote_bookmarks
            .sort_unstable_by(|a, b| a.symbol.cmp(&b.symbol));
        stats.changed_remote_tags.extend(more.changed_remote_tags);
        self.replaced.extend(other.replaced);
        self.stayed.extend(other.stayed);
    }
}

fn add_landed(landed: &mut Landed, detail: &ProposalDetail) {
    for group in &detail.groups {
        let head = group.merged_head_commit_id.as_deref();
        if let Some(head) = head.and_then(CommitId::try_from_hex) {
            let changes = group.change_ids.iter();
            let changes = changes.filter_map(ChangeId::try_from_reverse_hex);
            for change in changes {
                landed.entry(change).or_default().push(head.clone());
            }
        }
    }
}

/// What a server that was restored from a backup has no more.
struct Lost {
    /// The last operation that this repository has seen and the server still has.
    last: u64,
    /// The refs of the server after that one, unless it doesn't say.
    view: Option<pb::View>,
    /// What this repository knew of the server.
    before: EarlierEntry,
}

impl Download {
    /// The operation of the server that the answer shows.
    fn op_seq(&self) -> u64 {
        self.view.op_seq
    }

    /// Records that this answer of remote `name` is in the repository. The caller holds
    /// `lock_refs`.
    pub fn record(
        &self,
        workspace_command: &WorkspaceCommandHelper,
        name: &str,
    ) -> Result<(), CommandError> {
        let (op_seq, restores) = (self.op_seq(), &self.view.restores);
        let before = self.lost.as_ref().map(|lost| &lost.before);
        remotes::record_op_seq(workspace_command, name, op_seq, restores, before)
    }

    /// Whether the server has the ref `pr-N` of proposal `number`, if it was
    /// asked for.
    pub fn has_proposal(&self, number: u64) -> bool {
        let name = proposal_ref_name(number);
        self.view
            .proposals
            .iter()
            .any(|proposal| proposal.name == name)
    }
}

/// Asks remote `remote_name` for what `scope` names, and stores the objects
/// that the repository lacks. Changes no ref.
pub async fn download(
    workspace_command: &WorkspaceCommandHelper,
    remote_name: &str,
    entry: &RemoteEntry,
    scope: &FetchScope,
) -> Result<Download, CommandError> {
    let repo = workspace_command.repo();
    let proposals = scope.proposals.iter().copied();
    let request = pb::FetchRequest {
        bookmarks: match &scope.bookmarks {
            BookmarkScope::All => vec![],
            BookmarkScope::Named(names) => names.clone(),
            BookmarkScope::None => no_bookmarks(),
        },
        skip_tags: scope.skip_tags,
        capabilities: vec![CAPABILITY_ABORT_RECORD.to_owned()],
        proposals: proposals.clone().map(proposal_ref_name).collect(),
        ..Default::default()
    };
    let mut outcome = receive(workspace_command, remote_name, entry, request).await?;
    let view = outcome.header.view.take().unwrap_or_default();
    let sent: HashSet<&str> = (view.proposals.iter())
        .map(|proposal| proposal.name.as_str())
        .collect();
    let id_len = repo.store().commit_id_length();
    let tracked = remotes::tracked_proposals(repo.view(), RemoteName::new(remote_name));
    let client = entry.client().map_err(user_error)?;
    let mut landed = Landed::new();
    // A proposal that moved may have landed in part.
    for proposal in &view.proposals {
        let number = proposal_number(&proposal.name);
        let Some((number, old)) = number.and_then(|number| Some((number, tracked.get(&number)?)))
        else {
            continue;
        };
        let new = convert::ref_target_from_pb(proposal.target.as_ref(), id_len);
        if new.map_err(user_error)? == *old {
            continue;
        }
        match net(client.proposal(number)).await {
            Ok(detail) => add_landed(&mut landed, &detail),
            Err(err) if is_server_error(&err, "proposal_not_found") => {}
            // Visitors of a public project can fetch it, but not read this.
            Err(err) if is_unauthorized(&err) => {}
            Err(err) => return Err(user_error(err)),
        }
    }
    let mut ended = BTreeMap::new();
    for number in proposals.filter(|number| !sent.contains(&*proposal_ref_name(*number))) {
        let end = match net(client.proposal(number)).await {
            Ok(detail) if detail.proposal.state == ProposalState::Merged => {
                add_landed(&mut landed, &detail);
                ProposalEnd::Merged
            }
            Ok(detail) if detail.proposal.state == ProposalState::Closed => ProposalEnd::Closed,
            // Nothing says that its commits landed anywhere.
            _ => ProposalEnd::Unknown,
        };
        ended.insert(number, end);
    }
    Ok(Download {
        outcome,
        view,
        ended,
        landed,
        default_bookmark: entry.default_bookmark.clone(),
        lost: None,
    })
}

/// [`download`]s, then takes `lock_refs` and loads the repository again, to
/// [`apply`] the answer to. It is never older than what the repository has of
/// the server, unless that lost something.
pub async fn fetch(
    ui: &Ui,
    command: &CommandHelper,
    workspace_command: &WorkspaceCommandHelper,
    remote_name: &str,
    entry: &RemoteEntry,
    scope: &FetchScope,
) -> Result<(Download, WorkspaceCommandHelper, FileLock), CommandError> {
    let mut answer = download(workspace_command, remote_name, entry, scope).await?;
    let repo_path = workspace_command.repo_path();
    let (workspace_command, lock) = remotes::lock_workspace(ui, command, repo_path).await?;
    let current = remotes::current_entry(&workspace_command, remote_name, entry)?;
    if answer.op_seq() < current.op_seq {
        // Under the lock, nothing can overtake this one.
        answer = download(&workspace_command, remote_name, entry, scope).await?;
    }
    if let Some(last) = current.lost_after(answer.op_seq(), &answer.view.restores) {
        let client = entry.client().map_err(user_error)?;
        let view = match net(client.view_at(last)).await {
            Ok(view) => Some(view).filter(|view| view.op_seq == last),
            // Visitors may not see what was there before.
            Err(err) if is_unauthorized(&err) => None,
            Err(err) => return Err(user_error(err)),
        };
        let before = current.known_with(workspace_command.repo().view(), remote_name);
        answer.lost = Some(Lost { last, view, before });
    }
    fsutil::remove_if_exists(&received_path(repo_path, remote_name)).map_err(user_error)?;
    Ok((answer, workspace_command, lock))
}

pub struct Applied {
    pub stats: GitImportStats,
    /// The proposals that were tracked, and that the server no longer has.
    untracked: BTreeMap<u64, ProposalEnd>,
}

/// Applies the answer `download` of `remote` to `scope` to `mut_repo`. The
/// caller holds `lock_refs`, and has loaded the repository under it. Server
/// bookmarks with names reserved for proposal refs are skipped with a warning.
/// Only a fetch of all bookmarks untracks the proposals that the server no
/// longer has.
pub async fn apply(
    ui: &Ui,
    mut_repo: &mut MutableRepo,
    remote: &RemoteName,
    download: &Download,
    scope: &FetchScope,
    mut options: GitImportOptions,
) -> Result<Applied, CommandError> {
    let id_len = mut_repo.store().commit_id_length();
    let view = &download.view;
    let requested: Option<HashSet<&str>> = match &scope.bookmarks {
        BookmarkScope::All => None,
        BookmarkScope::Named(names) => {
            (download.outcome.header.partial).then(|| names.iter().map(String::as_str).collect())
        }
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
    let mut proposals =
        server_proposals(&view.proposals, &scope.proposals, id_len).map_err(user_error)?;
    let git_repo = git::get_git_repo(mut_repo.store())?;
    let sent = itertools::chain(
        bookmarks.iter().map(|(&name, id)| (name.to_owned(), id)),
        proposals
            .iter()
            .filter_map(|(number, id)| Some((proposal_ref_name(*number), id.as_ref()?))),
    );
    for (name, id) in sent {
        let is_commit = git_repo
            .find_header(gix::ObjectId::try_from(id.as_bytes()).map_err(user_error)?)
            .is_ok_and(|header| header.kind() == gix::object::Kind::Commit);
        if !is_commit {
            return Err(user_error(format!(
                "{} points to commit {} which the server did not send",
                RefName::new(&name).to_remote_symbol(remote),
                id.hex()
            )));
        }
    }

    mut_repo.ensure_remote(remote);
    let mut gone = BTreeMap::new();
    if let Some(lost) = &download.lost
        && rewind(mut_repo, remote, lost, view, &mut gone)?
    {
        writeln!(
            ui.warning_default(),
            "{}. Your commits and bookmarks stay, and `shl push` sends them again.",
            remotes::lost_message(remote.as_str(), lost.last)
        )?;
    }
    let tracked = remotes::tracked_proposals(mut_repo.view(), remote);
    if !scope.track_proposals {
        proposals.retain(|number, _| tracked.contains_key(number));
    }
    // What became of the commits of a merged proposal comes with the bookmarks,
    // and local work follows only if both arrive together.
    let all_bookmarks = requested.is_none();
    if !all_bookmarks {
        proposals.retain(|_, target| target.is_some());
    }
    let mut untracked: BTreeMap<u64, ProposalEnd> = (download.ended.iter())
        .filter(|(number, _)| all_bookmarks && tracked.contains_key(number))
        .map(|(number, end)| (*number, *end))
        .collect();
    // The commits of a proposal that didn't land are nowhere else, and may be
    // the user's own work or below it.
    let kept_heads: Vec<CommitId> = untracked
        .iter()
        .filter(|(_, end)| **end != ProposalEnd::Merged)
        .flat_map(|(number, _)| tracked[number].added_ids().cloned())
        .collect();
    let old_visible_heads = visible_heads(mut_repo.view());
    write_bookmark_refs(&git_repo, remote, &bookmarks, requested.as_ref()).map_err(user_error)?;
    // Bookmarks first: their abandonment then still pins the old proposal and
    // tag targets, which the imports below abandon themselves.
    // jj would also move what is on other bookmarks when it reappears on a
    // changed one, so `settle` does that part.
    let abandon = std::mem::take(&mut options.abandon_unreachable_commits);
    let stats = git::import_some_refs(mut_repo, &options, |kind, symbol| {
        kind == GitRefKind::Bookmark
            && symbol.remote == remote
            && !is_proposal_ref_name(symbol.name.as_str())
            && requested
                .as_ref()
                .is_none_or(|requested| requested.contains(symbol.name.as_str()))
    })
    .await?;
    options.abandon_unreachable_commits = abandon;
    let mut imported = Imported {
        stats: GitImportStats {
            rewritten_commit_ids: HashSet::new(),
            ..stats
        },
        ..Imported::default()
    };
    let mut proposal_heads = kept_heads.clone();
    proposal_heads.extend(proposals.values().flatten().cloned());
    for (number, target) in &tracked {
        if !proposals.contains_key(number) {
            proposal_heads.extend(target.added_ids().cloned());
        }
    }
    let mut commits = vec![];
    for id in &proposal_heads {
        commits.push(mut_repo.store().get_commit_async(id).await?);
    }
    mut_repo.index_commits(&commits).await.map_err(user_error)?;
    let import = Import {
        default_bookmark: Some(&download.default_bookmark),
        proposal_heads: &proposal_heads,
        ..Import::new(&options, &old_visible_heads)
    };
    let changes = &imported.stats.changed_remote_bookmarks;
    let settled = settle(mut_repo, remote, RemoteRefKind::Bookmark, changes, import).await?;
    imported.add(settled);
    let import_of_proposals = Import {
        earlier: Some(&imported),
        kept_heads: &kept_heads,
        landed: Some(&download.landed),
        ..import
    };
    let settled = import_proposals(mut_repo, remote, &proposals, import_of_proposals).await?;
    imported.add(settled);
    if !scope.skip_tags {
        let import = Import {
            old_visible_heads: &visible_heads(mut_repo.view()),
            earlier: Some(&imported),
            ..import
        };
        let settled = import_tags(mut_repo, remote, &view.tags, import).await?;
        imported.add(settled);
    }
    let work = mut_repo.view().wc_commit_ids().values().cloned().collect();
    let stayed = RevsetExpression::commits(imported.stayed);
    if !reached(mut_repo, &stayed, work).await?.is_empty() {
        writeln!(
            ui.status(),
            "Your work stays on the old version of a change, which another bookmark or proposal \
             has, or your bookmark would leave its branch."
        )?;
    }
    untracked.append(&mut gone);
    Ok(Applied {
        stats: imported.stats,
        untracked,
    })
}

/// Sets the remote-tracking refs of `remote` to where the server had them at the last operation that it still has, and
/// gives whether one was elsewhere. No commit and nothing local changes. A ref goes if its commit of then isn't here:
/// without a common ancestor, the import makes a conflict of two sides rather than take one. So does a proposal that
/// the server didn't have yet, and `gone` gets it: another one can have its number `now`.
fn rewind(
    mut_repo: &mut MutableRepo,
    remote: &RemoteName,
    lost: &Lost,
    now: &pb::View,
    gone: &mut BTreeMap<u64, ProposalEnd>,
) -> Result<bool, CommandError> {
    let id_len = mut_repo.store().commit_id_length();
    let nothing = pb::View::default();
    let then = lost.view.as_ref().unwrap_or(&nothing);
    let target_in = |refs: &[pb::Ref], name: &RefName| -> Result<RefTarget, CommandError> {
        let Some(found) = find_ref(refs, name.as_str()) else {
            return Ok(RefTarget::absent());
        };
        let target = convert::ref_target_from_pb(found.target.as_ref(), id_len);
        let target = target.map_err(user_error)?;
        for id in target.added_ids() {
            if !mut_repo.index().has_id(id)? {
                return Ok(RefTarget::absent());
            }
        }
        Ok(target)
    };
    let (mut bookmarks, mut tags) = (Vec::new(), Vec::new());
    for (name, old) in mut_repo.view().remote_bookmarks(remote) {
        let target = match proposal_number(name.as_str()) {
            None => target_in(&then.bookmarks, name)?,
            Some(number) => {
                let known =
                    lost.view.is_none() || find_ref(&then.proposals, name.as_str()).is_some();
                let mut target = target_in(&then.proposals, name)?;
                if known && target.is_absent() {
                    target = target_in(&now.proposals, name)?;
                }
                if target.is_absent() {
                    gone.insert(number, ProposalEnd::Unknown);
                }
                target
            }
        };
        if target != old.target {
            let state = old.state;
            bookmarks.push((name.to_owned(), RemoteRef { target, state }));
        }
    }
    for (name, old) in mut_repo.view().remote_tags(remote) {
        let target = target_in(&then.tags, name)?;
        if target != old.target {
            let state = old.state;
            tags.push((name.to_owned(), RemoteRef { target, state }));
        }
    }
    let changes = !(bookmarks.is_empty() && tags.is_empty());
    for (name, bookmark) in bookmarks {
        mut_repo.set_remote_bookmark(name.to_remote_symbol(remote), bookmark);
    }
    for (name, tag) in tags {
        mut_repo.set_remote_tag(name.to_remote_symbol(remote), tag);
    }
    remotes::export_remote_bookmarks(mut_repo, remote, |_| true)?;
    Ok(changes)
}

/// Sets the remote-tracking proposal refs `pr-N@<remote>` to `targets`
/// (`None` removes one), untracked (`RemoteRefState::New`, never merged into
/// a local bookmark), and mirrors them as the Git refs
/// `refs/remotes/<remote>/pr-N`. Commits only the old targets reached are
/// abandoned (`git.abandon-unreachable-commits`), and commits rewritten on
/// the server are recorded as rewrites, so `@` and other local descendants
/// are rebased onto the new versions. The caller holds `lock_refs`.
pub async fn import_proposals(
    mut_repo: &mut MutableRepo,
    remote: &RemoteName,
    targets: &BTreeMap<u64, Option<CommitId>>,
    import: Import<'_>,
) -> Result<Imported, CommandError> {
    let mut changes = Vec::new();
    for (number, target) in targets {
        let name = RefNameBuf::from(proposal_ref_name(*number));
        let symbol = name.to_remote_symbol(remote);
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
        return Ok(Imported::default());
    }
    add_new_heads(mut_repo, &changes).await?;
    for update in &changes {
        let proposal = RemoteRef {
            target: update.new_target.clone(),
            state: RemoteRefState::New,
        };
        mut_repo.set_remote_bookmark(update.symbol.as_ref(), proposal);
    }
    let mut imported = settle(mut_repo, remote, RemoteRefKind::Proposal, &changes, import).await?;
    let changed: HashSet<&RefName> = changes
        .iter()
        .map(|update| update.symbol.name.as_ref())
        .collect();
    remotes::export_remote_bookmarks(mut_repo, remote, |name| changed.contains(name))?;
    imported.stats.changed_remote_bookmarks = changes;
    Ok(imported)
}

/// Sets the remote tags to `server`'s. New ones are tracked, and tracked ones
/// merged into the local tags.
async fn import_tags(
    mut_repo: &mut MutableRepo,
    remote: &RemoteName,
    server: &[pb::Ref],
    import: Import<'_>,
) -> Result<Imported, CommandError> {
    let id_len = mut_repo.store().commit_id_length();
    let changes = diff_tags(remote, mut_repo.view(), server, id_len).map_err(user_error)?;
    add_new_heads(mut_repo, &changes).await?;
    for update in &changes {
        let symbol = update.symbol.as_ref();
        let old = &update.old_remote_ref;
        let tag = RemoteRef {
            target: update.new_target.clone(),
            state: if old == RemoteRef::absent_ref() {
                RemoteRefState::Tracked
            } else {
                old.state
            },
        };
        if tag.is_tracked() {
            mut_repo
                .merge_local_tag(symbol.name, old.tracked_target(), &tag.target)
                .await?;
        }
        mut_repo.set_remote_tag(symbol, tag);
    }
    let mut imported = settle(mut_repo, remote, RemoteRefKind::Tag, &changes, import).await?;
    imported.stats.changed_remote_tags = changes;
    Ok(imported)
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

/// Makes the new targets of `changes` visible.
async fn add_new_heads(
    mut_repo: &mut MutableRepo,
    changes: &[GitImportRefUpdate],
) -> Result<(), CommandError> {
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
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemoteRefKind {
    Bookmark,
    Tag,
    /// Remote bookmarks `pr-N` that are never tracked.
    Proposal,
}

/// Abandons and rewrites the commits that `changes` to refs of `kind`, which
/// the view has already, took from `remote`. The result has no changed refs.
async fn settle(
    mut_repo: &mut MutableRepo,
    remote: &RemoteName,
    kind: RemoteRefKind,
    changes: &[GitImportRefUpdate],
    import: Import<'_>,
) -> Result<Imported, CommandError> {
    let old_referenced_heads: Vec<CommitId> = changes
        .iter()
        .flat_map(|update| update.old_remote_ref.target.added_ids().cloned())
        .collect();
    if !import.options.abandon_unreachable_commits || old_referenced_heads.is_empty() {
        return Ok(Imported::default());
    }
    let earlier_changes = match (kind, import.earlier) {
        (RemoteRefKind::Proposal, Some(earlier)) => &*earlier.stats.changed_remote_bookmarks,
        _ => &[],
    };
    let new_referenced_heads: Vec<CommitId> = itertools::chain(earlier_changes, changes)
        .flat_map(|update| update.new_target.added_ids().cloned())
        .collect();
    let any_new_referenced = !new_referenced_heads.is_empty();
    let old_visible_heads = RevsetExpression::commits(import.old_visible_heads.to_vec());
    let old_referenced_heads = RevsetExpression::commits(old_referenced_heads);
    let new_referenced_heads = RevsetExpression::commits(new_referenced_heads);
    let branches = Branches::new(mut_repo, remote, kind, changes, earlier_changes, import).await?;
    let mut stayed = vec![];
    let mut replaced = vec![];
    let mut kept_heads = import.kept_heads.to_vec();
    let landed = landed_commits(
        mut_repo,
        &old_referenced_heads,
        &new_referenced_heads,
        &branches,
        import.landed,
    );
    for (old, new) in landed.await? {
        match new {
            Some(new) => replaced.push((old, new)),
            None => {
                stayed.push(old.clone());
                kept_heads.push(old);
            }
        }
    }
    kept_heads.extend(branches.targets(|_| true));
    kept_heads.extend_from_slice(import.proposal_heads);
    let mut abandoned_commits =
        unreachable_commits(mut_repo, &old_referenced_heads, kept_heads).await?;
    for commit in &abandoned_commits {
        if !import
            .earlier
            .is_some_and(|earlier| earlier.replaced.contains(commit.id()))
        {
            mut_repo.record_abandoned_commit(commit);
        }
    }
    let mut replacements = HashMap::new();
    if import.options.record_synthetic_predecessors && any_new_referenced {
        replacements = record_rewrites(
            mut_repo,
            &old_visible_heads,
            &old_referenced_heads,
            &new_referenced_heads,
            &branches,
            &mut stayed,
        )
        .await?;
    }
    let mut rewritten_commit_ids: HashSet<CommitId> = replacements.keys().cloned().collect();
    for (old, new) in replaced {
        if rewritten_commit_ids.contains(&old) {
            continue;
        }
        let new = match new {
            Replacement::Version(new) => {
                mut_repo.set_rewritten_commit(old.clone(), new.clone());
                rewritten_commit_ids.insert(old.clone());
                new
            }
            // Working copies get a new change on it instead of editing it.
            Replacement::Group(new) => {
                mut_repo.record_abandoned_commit_with_parents(old.clone(), [new.clone()]);
                new
            }
        };
        replacements.insert(old, new);
    }
    if kind == RemoteRefKind::Proposal {
        follow_the_stack(mut_repo, &abandoned_commits, &replacements).await?;
    }
    abandoned_commits.retain(|commit| !rewritten_commit_ids.contains(commit.id()));
    Ok(Imported {
        stats: GitImportStats {
            abandoned_commits,
            rewritten_commit_ids,
            ..GitImportStats::default()
        },
        replaced: replacements.into_keys().collect(),
        stayed,
    })
}

/// Commits referenced by local bookmarks or tags.
fn pinned_commit_ids(view: &View) -> Vec<CommitId> {
    itertools::chain(view.local_bookmarks(), view.local_tags())
        .flat_map(|(_, target)| target.added_ids())
        .cloned()
        .collect()
}

/// The visible commits.
fn visible() -> Arc<ResolvedRevsetExpression> {
    RevsetExpression::visible_heads().ancestors()
}

/// The visible commits that untracked remote bookmarks and tags have.
fn remotely_pinned(view: &View) -> Arc<ResolvedRevsetExpression> {
    let ids = itertools::chain(view.all_remote_bookmarks(), view.all_remote_tags())
        .filter(|(_, remote_ref)| !remote_ref.is_tracked())
        .flat_map(|(_, remote_ref)| remote_ref.target.added_ids())
        .cloned()
        .collect();
    RevsetExpression::commits(ids).intersection(&visible())
}

/// Decides which commits stay where they are although a new version of them
/// arrived:
///
/// 1. One that a tracked bookmark of the remote still has.
/// 2. One below a local bookmark that would leave the remote bookmark it
///    tracks, or get commits of another one.
/// 3. One that any other ref of the remote still has, unless the new version is
///    on the default bookmark.
#[derive(Default)]
struct Branches {
    /// The bookmarks of the remote, without its proposal refs.
    bookmarks: Vec<RemoteBookmark>,
    /// The targets of the proposal refs.
    proposals: Vec<CommitId>,
    default: Option<CommitId>,
    /// The targets of tracked bookmarks, each with the target of its local
    /// bookmark, if that has it as an ancestor.
    local: Vec<(CommitId, CommitId)>,
}

struct RemoteBookmark {
    tracked: bool,
    /// Its target before the fetch.
    at_start: Option<CommitId>,
    /// Its target before the changes that are settled now.
    before: Option<CommitId>,
    now: Option<CommitId>,
}

/// Whether `target`, if any, is `id` or a descendant of it.
async fn reaches(
    mut_repo: &MutableRepo,
    target: Option<&CommitId>,
    id: &CommitId,
) -> Result<bool, CommandError> {
    match target {
        Some(target) => Ok(mut_repo.index().is_ancestor(id, target).await?),
        None => Ok(false),
    }
}

/// The commits of `expression` that `heads` reach.
async fn reached(
    mut_repo: &MutableRepo,
    expression: &Arc<ResolvedRevsetExpression>,
    heads: Vec<CommitId>,
) -> Result<HashSet<CommitId>, CommandError> {
    let reached = expression.intersection(&RevsetExpression::commits(heads).ancestors());
    Ok(reached.evaluate(mut_repo)?.stream().try_collect().await?)
}

impl Branches {
    /// The refs of `remote` after `changes` to those of `kind`, and
    /// `earlier_changes` to its bookmarks.
    async fn new(
        mut_repo: &MutableRepo,
        remote: &RemoteName,
        kind: RemoteRefKind,
        changes: &[GitImportRefUpdate],
        earlier_changes: &[GitImportRefUpdate],
        import: Import<'_>,
    ) -> Result<Self, CommandError> {
        let view = mut_repo.view();
        let changes_bookmarks = kind == RemoteRefKind::Bookmark;
        let moved = if changes_bookmarks {
            changes
        } else {
            earlier_changes
        };
        let mut moved: HashMap<&RefName, Option<CommitId>> = moved
            .iter()
            .map(|update| {
                let old = update.old_remote_ref.target.as_normal().cloned();
                (&*update.symbol.name, old)
            })
            .collect();
        let mut branches = Self {
            proposals: import.proposal_heads.to_vec(),
            ..Self::default()
        };
        for (name, remote_ref) in view.remote_bookmarks(remote) {
            if is_proposal_ref_name(name.as_str()) {
                continue;
            }
            let now = remote_ref.target.as_normal().cloned();
            if import.default_bookmark == Some(name.as_str()) {
                branches.default = now.clone();
            }
            let tracked = remote_ref.is_tracked();
            if tracked
                && let (Some(base), Some(local)) = (&now, view.get_local_bookmark(name).as_normal())
                && mut_repo.index().is_ancestor(base, local).await?
            {
                branches.local.push((base.clone(), local.clone()));
            }
            let at_start = moved.remove(name).unwrap_or_else(|| now.clone());
            let before = if changes_bookmarks { &at_start } else { &now };
            branches.bookmarks.push(RemoteBookmark {
                tracked,
                before: before.clone(),
                at_start,
                now,
            });
        }
        Ok(branches)
    }

    fn targets(&self, filter: impl Fn(&RemoteBookmark) -> bool) -> Vec<CommitId> {
        let bookmarks = self.bookmarks.iter().filter(|bookmark| filter(bookmark));
        bookmarks.filter_map(|b| b.now.clone()).collect()
    }

    fn published(&self) -> Arc<ResolvedRevsetExpression> {
        RevsetExpression::commits(self.targets(|_| true)).intersection(&visible())
    }

    async fn on_default(
        &self,
        mut_repo: &MutableRepo,
        id: &CommitId,
    ) -> Result<bool, CommandError> {
        reaches(mut_repo, self.default.as_ref(), id).await
    }

    /// Whether replacing `old` with `new` would move a local bookmark off the
    /// remote one that it tracks, so that a push moves that sideways, or put
    /// commits below it that a bookmark without `old` has, or had before the
    /// fetch, so that a push adds them.
    async fn are_left(
        &self,
        mut_repo: &MutableRepo,
        old: &CommitId,
        new: &CommitId,
    ) -> Result<bool, CommandError> {
        for (base, local) in &self.local {
            if !reaches(mut_repo, Some(local), old).await?
                || reaches(mut_repo, Some(base), new).await?
            {
                continue;
            }
            if !reaches(mut_repo, Some(new), base).await? {
                return Ok(true);
            }
            let mut others = vec![];
            for bookmark in &self.bookmarks {
                if !reaches(mut_repo, bookmark.before.as_ref(), old).await? {
                    others.extend(bookmark.now.clone());
                }
                if !reaches(mut_repo, bookmark.at_start.as_ref(), old).await? {
                    others.extend(bookmark.at_start.clone());
                }
            }
            let added = RevsetExpression::commits(vec![base.clone(), local.clone()])
                .range(&RevsetExpression::commit(new.clone()));
            if !reached(mut_repo, &added, others).await?.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Moves what is on the lowest of the `abandoned` commits of a stack onto the
/// parents of what replaced the next commit above. The commits may have landed
/// with another proposal, which the parents then have, unlike the old base.
async fn follow_the_stack(
    mut_repo: &mut MutableRepo,
    abandoned: &[Commit],
    replacements: &HashMap<CommitId, CommitId>,
) -> Result<(), CommandError> {
    if replacements.is_empty() {
        return Ok(());
    }
    let gone: HashSet<&CommitId> = abandoned.iter().map(Commit::id).collect();
    let is_gone = |id: &CommitId| gone.contains(id) || replacements.contains_key(id);
    for commit in abandoned {
        if replacements.contains_key(commit.id()) || commit.parent_ids().iter().any(is_gone) {
            continue;
        }
        let above = RevsetExpression::commits(replacements.keys().cloned().collect())
            .intersection(&RevsetExpression::commit(commit.id().clone()).descendants());
        let above: Vec<CommitId> = above
            .roots()
            .evaluate(mut_repo)?
            .stream()
            .try_collect()
            .await?;
        if let Some(next) = above.first() {
            let new = &replacements[next];
            let new = mut_repo.store().get_commit_async(new).await?;
            let parents = new.parent_ids().to_vec();
            mut_repo.record_abandoned_commit_with_parents(commit.id().clone(), parents);
        }
    }
    Ok(())
}

/// What stands for a commit that a merge landed.
enum Replacement {
    /// The same change on the target bookmark.
    Version(CommitId),
    /// The last commit of its merge group, which has the change in it.
    Group(CommitId),
}

/// The commits of `landed` changes that `old_heads` reach, but neither
/// `new_heads`, `branches`, an untracked remote ref nor where they landed, with
/// what replaces them: `None` if no bookmark of the remote has that here, or if
/// it is on another branch than a local bookmark.
async fn landed_commits(
    mut_repo: &MutableRepo,
    old_heads: &Arc<ResolvedRevsetExpression>,
    new_heads: &Arc<ResolvedRevsetExpression>,
    branches: &Branches,
    landed: Option<&Landed>,
) -> Result<Vec<(CommitId, Option<Replacement>)>, CommandError> {
    let Some(landed) = landed.filter(|landed| !landed.is_empty()) else {
        return Ok(vec![]);
    };
    let index = mut_repo.index();
    let mut present = vec![];
    for id in landed.values().flatten().unique() {
        if index.has_id(id)? {
            present.push(id.clone());
        }
    }
    // A later force-push may have dropped what a merge made.
    let published = branches.published();
    let targets = RevsetExpression::commits(present).intersection(&published.ancestors());
    let pins = RevsetExpression::union_all(&[
        new_heads.clone(),
        targets.clone(),
        published,
        // Also those that are hidden.
        RevsetExpression::commits(branches.proposals.clone()),
        remotely_pinned(mut_repo.view()),
    ]);
    let targets: HashSet<CommitId> = targets.evaluate(mut_repo)?.stream().try_collect().await?;
    let old = pins.range(old_heads).intersection(&visible());
    let old: Vec<(CommitId, ChangeId)> = old
        .evaluate(mut_repo)?
        .commit_change_ids()
        .try_collect()
        .await?;
    let mut commits = vec![];
    for (id, change) in old {
        let Some(places) = landed.get(&change) else {
            continue;
        };
        let mut found = None;
        for target in places.iter().filter(|id| targets.contains(id)) {
            if branches.are_left(mut_repo, &id, target).await? {
                continue;
            }
            found = Some(target);
            if branches.on_default(mut_repo, target).await? {
                break;
            }
        }
        let Some(target) = found else {
            commits.push((id, None));
            continue;
        };
        // An earlier fetch may have brought the landed versions already.
        let mut versions = vec![];
        if let Some(found) = mut_repo.resolve_change_id(&change)? {
            for (_, version) in found.visible_with_offsets() {
                if index.is_ancestor(version, target).await? {
                    versions.push(version.clone());
                }
            }
        }
        let replacement = match versions.as_slice() {
            [version] => Replacement::Version(version.clone()),
            _ => Replacement::Group(target.clone()),
        };
        commits.push((id, Some(replacement)));
    }
    Ok(commits)
}

/// The commits that were only reachable from old remote ref targets (and not
/// from `kept_heads`).
async fn unreachable_commits(
    mut_repo: &MutableRepo,
    hidable_heads: &Arc<ResolvedRevsetExpression>,
    kept_heads: Vec<CommitId>,
) -> Result<Vec<Commit>, CommandError> {
    let pinned_expression = RevsetExpression::union_all(&[
        RevsetExpression::commits(pinned_commit_ids(mut_repo.view())),
        remotely_pinned(mut_repo.view()),
        RevsetExpression::commits(kept_heads),
        RevsetExpression::root(),
    ]);
    let abandoned_expression = pinned_expression
        .range(hidable_heads)
        .intersection(&visible());
    Ok(abandoned_expression
        .evaluate(mut_repo)?
        .stream()
        .commits(mut_repo.store())
        .try_collect()
        .await?)
}

/// Maps old commits to the fetched commits that replaced them (matched by
/// change ID) like jj-lib's `record_synthetic_predecessors`, so descendants
/// are rebased onto the new versions. What stays according to [`Branches`] goes
/// to `stayed`. Returns the old commit IDs that have been mapped, with a new one
/// of each.
async fn record_rewrites(
    mut_repo: &mut MutableRepo,
    old_visible_heads: &Arc<ResolvedRevsetExpression>,
    old_referenced_heads: &Arc<ResolvedRevsetExpression>,
    new_referenced_heads: &Arc<ResolvedRevsetExpression>,
    branches: &Branches,
    stayed: &mut Vec<CommitId>,
) -> Result<HashMap<CommitId, CommitId>, CommandError> {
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
    // Previously abandoned commits shouldn't be rewritten again.
    let gone = new_referenced_heads
        .range(old_referenced_heads)
        .intersection(&old_visible_heads.ancestors());
    let old_referenced = change_map(mut_repo, gone.clone()).await?;
    let new_referenced =
        change_map(mut_repo, old_visible_heads.range(new_referenced_heads)).await?;
    let tracked = reached(mut_repo, &gone, branches.targets(|b| b.tracked)).await?;
    let mut others = branches.targets(|b| !b.tracked);
    others.extend_from_slice(&branches.proposals);
    let others = reached(mut_repo, &gone, others).await?;
    let mut rewritten = HashMap::new();
    for (change_id, new_commit_ids) in &new_referenced {
        let Some(old_commit_ids) = old_referenced.get(change_id) else {
            continue;
        };
        for old in old_commit_ids {
            if tracked.contains(old) {
                stayed.push(old.clone());
                continue;
            }
            let mut versions = vec![];
            let mut on_default = vec![];
            for new in new_commit_ids {
                if branches.are_left(mut_repo, old, new).await? {
                    continue;
                }
                if branches.on_default(mut_repo, new).await? {
                    on_default.push(new.clone());
                } else if !others.contains(old) {
                    versions.push(new.clone());
                }
            }
            if !on_default.is_empty() {
                versions = on_default;
            }
            let Some(first) = versions.first() else {
                stayed.push(old.clone());
                continue;
            };
            rewritten.insert(old.clone(), first.clone());
            if versions.len() == 1 {
                mut_repo.set_rewritten_commit(old.clone(), versions.remove(0));
            } else {
                mut_repo.set_divergent_rewrite(old.clone(), versions);
            }
        }
    }
    Ok(rewritten)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use jj_lib::config::ConfigLayer;
    use jj_lib::config::ConfigSource;
    use jj_lib::config::StackedConfig;
    use jj_lib::ref_name::WorkspaceName;
    use jj_lib::settings::UserSettings;
    use jj_lib::workspace::Workspace;

    use super::*;

    const HISTORIES: u64 = 400;
    const BOOKMARKS: [&str; 4] = ["main", "release", "feat", "feat2"];

    fn remote() -> &'static RemoteName {
        RemoteName::new("origin")
    }

    /// SplitMix64.
    struct Random(u64);

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((z ^ (z >> 31)) % n as u64) as usize
        }

        fn pick<T: Clone>(&mut self, of: &[T]) -> T {
            of[self.below(of.len())].clone()
        }
    }

    struct Proposal {
        head: CommitId,
        target: &'static str,
    }

    /// A server and a repository that fetches from it. They share the object store.
    struct History {
        _dir: tempfile::TempDir,
        random: Random,
        local: MutableRepo,
        /// The server's commits, which the local repository only has once fetched.
        server: MutableRepo,
        bookmarks: BTreeMap<&'static str, CommitId>,
        proposals: BTreeMap<u64, Proposal>,
        next_proposal: u64,
        ended: BTreeMap<u64, ProposalEnd>,
        /// For each proposal, the changes that merges landed, and where.
        merged: BTreeMap<u64, Vec<(ChangeId, CommitId)>>,
        commits: usize,
        log: String,
        /// The parent of all others.
        first: CommitId,
        /// Whether a restore lost operations of the server since the last fetch, and what it had in the backup if the
        /// repository may know that.
        lost: Option<Option<pb::View>>,
    }

    impl History {
        /// The first fetch has just been, and the repository tracks some bookmarks.
        async fn new(seed: u64) -> Self {
            let dir = shelter_testing::temp_dir();
            let mut config = StackedConfig::with_defaults();
            let random_ids = format!("debug.randomness-seed = {seed}");
            config.add_layer(ConfigLayer::parse(ConfigSource::User, &random_ids).unwrap());
            let settings = UserSettings::from_config(config).unwrap();
            let (_, repo) =
                Workspace::init_internal_git(&settings, dir.path(), gix::hash::Kind::Sha1)
                    .await
                    .unwrap();
            let new_repo = || MutableRepo::new(repo.clone(), repo.readonly_index(), repo.view());
            let root = repo.store().root_commit_id().clone();
            let mut history = Self {
                _dir: dir,
                random: Random(seed),
                local: new_repo(),
                server: new_repo(),
                bookmarks: BTreeMap::new(),
                proposals: BTreeMap::new(),
                next_proposal: 1,
                ended: BTreeMap::new(),
                merged: BTreeMap::new(),
                commits: 0,
                log: format!("seed {seed}:"),
                first: root.clone(),
                lost: None,
            };
            history.first = history.commit(false, &root, None).await;
            for name in BOOKMARKS {
                // Next to `main` or on it.
                let main = history.bookmarks.get("main").cloned();
                let main = main.filter(|_| history.random.below(2) == 0);
                let on = main.unwrap_or_else(|| history.first.clone());
                let head = history.commit(false, &on, None).await;
                history.bookmarks.insert(name, head);
            }
            assert!(history.fetch().await);
            for name in BOOKMARKS {
                if name == "main" || history.random.below(2) == 0 {
                    write!(history.log, " track {name}").unwrap();
                    let symbol = RefName::new(name).to_remote_symbol(remote());
                    history.local.track_remote_bookmark(symbol).await.unwrap();
                }
            }
            history
        }

        async fn commit(
            &mut self,
            local: bool,
            parent: &CommitId,
            change: Option<&ChangeId>,
        ) -> CommitId {
            self.commits += 1;
            let repo = if local {
                &mut self.local
            } else {
                &mut self.server
            };
            let tree = repo.store().empty_merged_tree();
            let mut builder = repo
                .new_commit(vec![parent.clone()], tree)
                .set_description(format!("{}\n", self.commits));
            if let Some(change) = change {
                builder = builder.set_change_id(change.clone());
            }
            builder.write().await.unwrap().id().clone()
        }

        async fn get(&self, id: &CommitId) -> Commit {
            self.local.store().get_commit_async(id).await.unwrap()
        }

        /// `id` and its ancestors but the root, newest first. Nothing here is a merge.
        async fn line(&self, id: &CommitId) -> Vec<CommitId> {
            let mut line = vec![];
            let mut next = id.clone();
            while next != *self.local.store().root_commit_id() {
                let parent = self.get(&next).await.parent_ids()[0].clone();
                line.push(std::mem::replace(&mut next, parent));
            }
            line
        }

        /// The commits of `head` that `base` lacks, oldest first.
        async fn stack(&self, base: &CommitId, head: &CommitId) -> Vec<CommitId> {
            let below = self.line(base).await;
            let mut stack = self.line(head).await;
            stack.retain(|id| !below.contains(id));
            stack.reverse();
            stack
        }

        /// New versions of the commits of `stack` on `onto`.
        async fn rebase(&mut self, stack: &[CommitId], onto: &CommitId) -> CommitId {
            let mut head = onto.clone();
            for id in stack {
                let commit = self.get(id).await;
                if commit.parent_ids()[0] == head {
                    head = id.clone();
                } else {
                    head = self.commit(false, &head, Some(commit.change_id())).await;
                }
            }
            head
        }

        /// Rewrites one of the newest commits of `head`, but none that `base` has.
        async fn amend(&mut self, base: &CommitId, head: &CommitId) -> CommitId {
            let stack = self.stack(base, head).await;
            if stack.is_empty() {
                return head.clone();
            }
            let at = self.random.below(stack.len());
            let commit = self.get(&stack[at]).await;
            let parent = commit.parent_ids()[0].clone();
            let new = self.commit(false, &parent, Some(commit.change_id())).await;
            self.rebase(&stack[at + 1..], &new).await
        }

        async fn server_step(&mut self) {
            let names: Vec<_> = self.bookmarks.keys().copied().collect();
            let name = self.random.pick(&names);
            let head = self.bookmarks[name].clone();
            let numbers: Vec<_> = self.proposals.keys().copied().collect();
            let step = self.random.below(12);
            write!(self.log, " {step}:{name}").unwrap();
            match step {
                0 | 1 => {
                    let new = self.commit(false, &head, None).await;
                    self.bookmarks.insert(name, new);
                }
                2 => {
                    let new = self.amend(&self.first.clone(), &head).await;
                    self.bookmarks.insert(name, new);
                }
                3 => {
                    // Fast-forwards another bookmark, or creates it.
                    let other = self.random.pick(&BOOKMARKS);
                    let ahead = match self.bookmarks.get(other) {
                        Some(target) => self.line(&head).await.contains(target),
                        None => true,
                    };
                    if ahead {
                        self.bookmarks.insert(other, head);
                    }
                }
                4 if name != "main" && name != "release" => {
                    self.bookmarks.remove(name);
                }
                5..=7 => {
                    // Of a bookmark, of new commits, or on top of another proposal.
                    let target = self.random.pick(&["main", "release"]);
                    let mut head = match numbers.as_slice() {
                        [] => head,
                        _ if self.random.below(2) == 0 => head,
                        _ => self.proposals[&self.random.pick(&numbers)].head.clone(),
                    };
                    for _ in 0..self.random.below(3) {
                        head = self.commit(false, &head, None).await;
                    }
                    let proposal = Proposal { head, target };
                    self.proposals.insert(self.next_proposal, proposal);
                    self.next_proposal += 1;
                }
                _ if !numbers.is_empty() => {
                    let number = self.random.pick(&numbers);
                    write!(self.log, "#{number}").unwrap();
                    let Proposal { head, target } = self.proposals.remove(&number).unwrap();
                    let onto = self.bookmarks[target].clone();
                    let stack = self.stack(&onto, &head).await;
                    if step == 8 {
                        let head = self.amend(&onto, &head).await;
                        self.proposals.insert(number, Proposal { head, target });
                    } else if step == 9 && self.random.below(2) == 0 {
                        self.ended.insert(number, ProposalEnd::Closed);
                    } else {
                        self.merge(number, target, &stack).await;
                    }
                }
                _ => {}
            }
        }

        /// Merges a part of a proposal, or all.
        async fn merge(&mut self, number: u64, target: &'static str, stack: &[CommitId]) {
            let onto = self.bookmarks[target].clone();
            let part = self.random.below(stack.len() + 1).max(1).min(stack.len());
            let part = if self.random.below(2) == 0 {
                stack.len()
            } else {
                part
            };
            let squash = self.random.below(2) == 0;
            write!(self.log, " {part}/{} squash {squash}", stack.len()).unwrap();
            let (lands, rest) = stack.split_at(part);
            let landed = if squash && part > 0 {
                self.commit(false, &onto, None).await
            } else {
                self.rebase(lands, &onto).await
            };
            for id in lands {
                let change = self.get(id).await.change_id().clone();
                let merged = self.merged.entry(number).or_default();
                merged.push((change, landed.clone()));
            }
            self.bookmarks.insert(target, landed.clone());
            if rest.is_empty() {
                self.ended.insert(number, ProposalEnd::Merged);
            } else {
                let head = self.rebase(rest, &landed).await;
                self.proposals.insert(number, Proposal { head, target });
            }
        }

        /// Local work on something that the last fetch brought, maybe on a local bookmark.
        async fn local_step(&mut self) {
            let view = self.local.view();
            let on: Vec<(RefNameBuf, CommitId)> = itertools::chain(
                view.local_bookmarks(),
                view.remote_bookmarks(remote())
                    .map(|(name, remote_ref)| (name, &remote_ref.target)),
            )
            .filter_map(|(name, target)| Some((name.to_owned(), target.as_normal()?.clone())))
            .collect();
            // Often unpublished work on `main` that is then proposed to `release`.
            let promote = self.random.below(3) == 0;
            let main = self.local_bookmark("main").filter(|_| promote);
            let (name, target) = match main {
                Some(main) => (RefNameBuf::from("main"), main),
                None => self.random.pick(&on),
            };
            write!(self.log, " work on {}", name.as_str()).unwrap();
            let mut work = target.clone();
            for _ in 0..self.random.below(3) {
                work = self.commit(true, &work, None).await;
            }
            let commit = self.get(&work).await;
            self.local
                .edit(WorkspaceName::DEFAULT.to_owned(), &commit)
                .await
                .unwrap();
            let bookmark = if promote {
                "main"
            } else {
                self.random.pick(&BOOKMARKS)
            };
            let local = self.local.view().get_local_bookmark(RefName::new(bookmark));
            if let Some(local) = local.as_normal()
                && self.line(&work).await.contains(local)
            {
                write!(self.log, " set {bookmark}").unwrap();
                self.local
                    .set_local_bookmark_target(RefName::new(bookmark), RefTarget::normal(work));
            }
            self.local.rebase_descendants().await.unwrap();
            if promote {
                let target = "release";
                write!(self.log, " propose to {target}").unwrap();
                let head = self.work();
                self.proposals
                    .insert(self.next_proposal, Proposal { head, target });
                self.next_proposal += 1;
            }
        }

        /// What [`download`] asks for: the merges of the tracked proposals that moved, then
        /// of those that ended.
        fn landed(&self) -> Landed {
            let tracked = remotes::tracked_proposals(self.local.view(), remote());
            let moved = tracked.iter().filter(|(number, target)| {
                let proposal = self.proposals.get(number);
                proposal.is_some_and(|proposal| target.as_normal() != Some(&proposal.head))
            });
            let ended = tracked
                .iter()
                .filter(|(number, _)| self.ended.get(number) == Some(&ProposalEnd::Merged));
            let mut landed = Landed::new();
            for (number, _) in moved.chain(ended) {
                for (change, place) in self.merged.get(number).into_iter().flatten() {
                    landed
                        .entry(change.clone())
                        .or_default()
                        .push(place.clone());
                }
            }
            landed
        }

        /// Whether a merge landed `change` in `line`.
        fn landed_in(&self, change: &ChangeId, line: &[CommitId]) -> bool {
            let merged = self.merged.values().flatten();
            merged
                .filter(|(landed, _)| landed == change)
                .any(|(_, place)| line.contains(place))
        }

        /// The commits that the refs of the server are at.
        fn heads(&self) -> Vec<CommitId> {
            let proposals = self.proposals.values().map(|proposal| &proposal.head);
            self.bookmarks.values().chain(proposals).cloned().collect()
        }

        /// The refs of the server.
        fn view(&self) -> pb::View {
            let pb_ref = |name: &str, id: &CommitId| pb::Ref {
                name: name.to_owned(),
                target: Some(pb::RefTarget {
                    terms: vec![convert::id_bytes(id)],
                }),
            };
            let bookmarks = self.bookmarks.iter().map(|(name, id)| pb_ref(name, id));
            let proposals = self.proposals.iter();
            let mut proposals: Vec<pb::Ref> = proposals
                .map(|(number, p)| pb_ref(&proposal_ref_name(*number), &p.head))
                .collect();
            proposals.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            pb::View {
                bookmarks: bookmarks.collect(),
                proposals,
                ..Default::default()
            }
        }

        /// Returns whether it worked.
        async fn fetch(&mut self) -> bool {
            let download = Download {
                outcome: FetchOutcome {
                    header: pb::FetchResponseHeader::default(),
                    commits: vec![],
                    objects: 0,
                    bytes: 0,
                },
                view: self.view(),
                ended: self.ended.clone(),
                landed: self.landed(),
                default_bookmark: "main".to_owned(),
                lost: self.lost.take().map(|view| Lost {
                    last: 1,
                    view,
                    before: EarlierEntry::default(),
                }),
            };
            let scope = FetchScope {
                proposals: (1..self.next_proposal).collect(),
                track_proposals: true,
                ..FetchScope::default()
            };
            let options = GitImportOptions {
                abandon_unreachable_commits: true,
                record_synthetic_predecessors: true,
                remote_auto_track_bookmarks: HashMap::new(),
            };
            let repo = &mut self.local;
            apply(&Ui::null(), repo, remote(), &download, &scope, options)
                .await
                .unwrap_or_else(|err| panic!("{}: {}", self.log, err.error));
            match self.local.rebase_descendants().await {
                Ok(_) => true,
                // Work that goes back to where it was within a second would be the same commit.
                Err(err) if format!("{err:?}").contains("already exists") => false,
                Err(err) => panic!("{}: {err}", self.log),
            }
        }

        /// The refs of the remote, and whether a local bookmark tracks them.
        fn remote_refs(&self) -> BTreeMap<String, (CommitId, bool)> {
            let refs = self.local.view().remote_bookmarks(remote());
            refs.filter_map(|(name, remote_ref)| {
                let target = remote_ref.target.as_normal()?.clone();
                Some((name.as_str().to_owned(), (target, remote_ref.is_tracked())))
            })
            .collect()
        }

        fn work(&self) -> CommitId {
            self.local.view().wc_commit_ids()[WorkspaceName::DEFAULT].clone()
        }

        fn local_bookmark(&self, name: &str) -> Option<CommitId> {
            let target = self.local.view().get_local_bookmark(RefName::new(name));
            target.as_normal().cloned()
        }

        async fn changes(&self, commits: &[CommitId]) -> HashSet<ChangeId> {
            let mut changes = HashSet::new();
            for id in commits {
                changes.insert(self.get(id).await.change_id().clone());
            }
            changes
        }

        /// Fetches, and checks what moved. Returns whether local work did, or
        /// `None` if the history can't go on.
        async fn checked_fetch(&mut self) -> Option<bool> {
            let refs = self.remote_refs();
            let mut before = BTreeMap::new();
            for (name, (target, _)) in &refs {
                before.insert(name.clone(), self.line(target).await);
            }
            let work = self.line(&self.work()).await;
            let mut locals = vec![];
            for (name, (target, _)) in refs.iter().filter(|(_, (_, tracked))| *tracked) {
                if let Some(local) = self.local_bookmark(name) {
                    locals.push((name.clone(), target.clone(), self.line(&local).await));
                }
            }
            let published: HashSet<_> = before.values().flatten().cloned().collect();
            let mut own = work.clone();
            own.extend(locals.iter().flat_map(|(_, _, line)| line).cloned());
            own.retain(|id| !published.contains(id));
            let own = self.changes(&own).await;

            if !self.fetch().await {
                return None;
            }

            let refs = self.remote_refs();
            let mut now = BTreeMap::new();
            for (name, (target, _)) in &refs {
                now.insert(name.clone(), self.line(target).await);
            }
            let work_now = self.line(&self.work()).await;
            self.check_line(&work, &work_now, &refs, &before, &now)
                .await;

            let mut visible = work_now.clone();
            for (name, base, line) in &locals {
                let Some(local) = self.local_bookmark(name) else {
                    // Deleted, or both sides moved.
                    for id in self
                        .local
                        .view()
                        .get_local_bookmark(RefName::new(name))
                        .added_ids()
                    {
                        visible.extend(self.line(id).await);
                    }
                    continue;
                };
                let line_now = self.line(&local).await;
                visible.extend(line_now.iter().cloned());
                let Some((target, _)) = refs.get(name) else {
                    continue;
                };
                if line.first() == Some(base) {
                    assert_eq!(local, *target, "{name} is not the server's:{}", self.log);
                }
                if !line.contains(target) {
                    continue;
                }
                assert!(
                    line_now.contains(target),
                    "{name} left its branch:{}",
                    self.log
                );
                let changes_now = self.changes(&line_now).await;
                for id in line {
                    let change = self.get(id).await.change_id().clone();
                    assert!(
                        changes_now.contains(&change)
                            || before[name].contains(id)
                            || self.landed_in(&change, &now[name]),
                        "{name} lost a commit of its own:{}",
                        self.log
                    );
                }
                let lost = self.lowest_lost(line, &line_now).await;
                for (other, commits) in &now {
                    let had = before.get(other);
                    if is_proposal_ref_name(other)
                        || lost.is_some_and(|id| had.is_some_and(|had| had.contains(id)))
                    {
                        continue;
                    }
                    for id in commits.iter().filter(|id| line_now.contains(id)) {
                        assert!(
                            line.contains(id) || now[name].contains(id),
                            "{name} got commits of {other}:{}",
                            self.log
                        );
                    }
                }
            }
            for head in self.local.view().heads() {
                visible.extend(self.line(head).await);
            }
            let visible = self.changes(&visible).await;
            assert!(own.is_subset(&visible), "lost a local change:{}", self.log);
            Some(work != work_now)
        }

        async fn lowest_lost<'a>(
            &self,
            line: &'a [CommitId],
            line_now: &[CommitId],
        ) -> Option<&'a CommitId> {
            line.iter().rfind(|id| !line_now.contains(id))
        }

        /// Checks that local work only left commits that it may leave.
        async fn check_line(
            &self,
            line: &[CommitId],
            line_now: &[CommitId],
            refs: &BTreeMap<String, (CommitId, bool)>,
            before: &BTreeMap<String, Vec<CommitId>>,
            now: &BTreeMap<String, Vec<CommitId>>,
        ) {
            // The newest commit of the line that a ref had is on the branch of the work.
            let had = |id: &&CommitId| before.values().any(|had| had.contains(id));
            let Some(top) = line.iter().find(had) else {
                return;
            };
            if line_now.contains(top) || !now.values().any(|now| now.contains(top)) {
                return;
            }
            for (name, _) in refs.iter().filter(|(_, (_, tracked))| *tracked) {
                assert!(!now[name].contains(top), "work left {name}:{}", self.log);
            }
            // Something of that branch landed on the default bookmark.
            let main = &now["main"];
            let on_main = self.changes(main).await;
            let mut landed = false;
            for id in line.iter().filter(|id| !line_now.contains(id)) {
                let change = self.get(id).await.change_id().clone();
                landed |= on_main.contains(&change) || self.landed_in(&change, main);
            }
            assert!(
                landed,
                "work left a branch that neither was rewritten nor merged:{}",
                self.log
            );
        }
    }

    /// Returns how often local work moved.
    async fn run_history(seed: u64) -> usize {
        let mut history = History::new(seed).await;
        let mut moved = 0;
        for _ in 0..5 {
            history.local_step().await;
            for _ in 0..=history.random.below(4) {
                history.server_step().await;
            }
            history.log.push_str(" | fetch |");
            let Some(work_moved) = history.checked_fetch().await else {
                break;
            };
            moved += usize::from(work_moved);
        }
        moved
    }

    /// Merges whose commits a force-push dropped (the first makes `main` get commits of `release`,
    /// the third puts it on an outdated squashed commit), and overlapping proposals.
    #[test]
    fn local_work_stays_when_a_force_push_drops_a_merge() {
        for seed in [8104, 11746, 28193, 68881] {
            futures::executor::block_on(run_history(seed));
        }
    }

    /// The sum of what `run` gives for each history.
    fn run_all<F: Future<Output = usize>>(run: impl Fn(u64) -> F + Sync) -> usize {
        const THREADS: u64 = 8;
        std::thread::scope(|scope| {
            let threads: Vec<_> = (0..THREADS)
                .map(|first| {
                    let (run, seeds) = (&run, (first..HISTORIES).step_by(THREADS as usize));
                    scope.spawn(move || -> usize {
                        seeds
                            .map(|seed| futures::executor::block_on(run(seed)))
                            .sum()
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .sum()
        })
    }

    /// Random pushes, force-pushes, proposals and merges, with local work in between.
    #[test]
    fn local_work_only_leaves_a_branch_that_was_rewritten_or_merged() {
        let moved = run_all(run_history);
        assert!(moved > HISTORIES as usize / 4, "moved only {moved} times");
    }

    /// The server goes back to a backup, and others go on there. Returns how many commits were only here then.
    async fn run_restored(seed: u64) -> usize {
        let mut history = History::new(seed).await;
        for _ in 0..history.random.below(2) {
            history.local_step().await;
            history.server_step().await;
            if !history.fetch().await {
                return 0;
            }
        }
        let backup = (
            history.bookmarks.clone(),
            history.view(),
            history.next_proposal,
            (history.ended.clone(), history.merged.clone()),
        );
        let proposals = history.proposals.iter();
        let proposals: BTreeMap<_, _> = proposals
            .map(|(number, p)| (*number, (p.head.clone(), p.target)))
            .collect();
        let known = history.heads();
        history.log.push_str(" | backup |");
        for _ in 0..=history.random.below(2) {
            for _ in 0..=history.random.below(3) {
                history.server_step().await;
            }
            history.log.push_str(" | fetch |");
            if !history.fetch().await {
                return 0;
            }
            history.local_step().await;
        }

        let (bookmarks, then, next_proposal, ends) = backup;
        history.log.push_str(" | restore |");
        history.bookmarks.clone_from(&bookmarks);
        (history.next_proposal, (history.ended, history.merged)) = (next_proposal, ends);
        let proposals = proposals.into_iter();
        history.proposals = proposals
            .map(|(number, (head, target))| (number, Proposal { head, target }))
            .collect();
        for _ in 0..history.random.below(4) {
            history.server_step().await;
        }
        let is_known = history.random.below(4) > 0;
        history.lost = Some(is_known.then_some(then));

        // What only this repository has now, and its bookmarks.
        let mut on_server = HashSet::new();
        for head in known.iter().chain(&history.heads()) {
            on_server.extend(history.line(head).await);
        }
        let mut here = vec![];
        for head in history.local.view().heads() {
            here.extend(history.line(head).await);
        }
        here.retain(|id| !on_server.contains(id));
        let mut locals = vec![];
        for (name, target) in history.local.view().local_bookmarks() {
            if let Some(id) = target.as_normal().filter(|id| !on_server.contains(id)) {
                locals.push((name.to_owned(), history.get(id).await.change_id().clone()));
            }
        }
        let here = history.changes(&here).await;
        write!(history.log, " | fetch, known {is_known} |").unwrap();
        if !history.fetch().await {
            return 0;
        }

        let mut visible = vec![];
        for head in history.local.view().heads() {
            visible.extend(history.line(head).await);
        }
        let visible = history.changes(&visible).await;
        assert!(here.is_subset(&visible), "lost a change:{}", history.log);
        for (name, change) in &locals {
            let mut line = vec![];
            for id in history.local.view().get_local_bookmark(name).added_ids() {
                line.extend(history.line(id).await);
            }
            let changes = history.changes(&line).await;
            assert!(
                changes.contains(change),
                "{} went back:{}",
                name.as_str(),
                history.log
            );
        }
        // A push would now put the local bookmark in place of the server's. That is right if nobody moved that since the
        // backup.
        for (name, (on_remote, tracked)) in history.remote_refs() {
            let Some(local) = history.local_bookmark(&name).filter(|_| tracked) else {
                continue;
            };
            let is_related = history.line(&local).await.contains(&on_remote)
                || history.line(&on_remote).await.contains(&local);
            let was_there = bookmarks.get(&*name) == Some(&on_remote);
            assert!(
                is_related || was_there,
                "{name} hides what others pushed:{}",
                history.log
            );
        }
        here.len()
    }

    /// The same, and the server is restored from a backup at some time.
    #[test]
    fn nothing_goes_when_a_server_is_restored() {
        let only_here = run_all(run_restored);
        assert!(only_here > HISTORIES as usize, "only {only_here} commits");
    }
}
