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
use jj_cli::command_error::CommandError;
use jj_cli::command_error::user_error;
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

use crate::client::Client;
use crate::convert;
use crate::load_remote;
use crate::objects::FetchOutcome;
use crate::objects::GitObjects;
use crate::objects::fetch_and_import;
use crate::remotes;
use crate::remotes::RemoteEntry;
use crate::runtime::net;
use crate::user_err;

#[derive(clap::Args, Clone, Debug)]
pub struct FetchArgs {
    /// The Shelter remote to fetch from (default: the only remote, or
    /// `origin`)
    #[arg(long)]
    remote: Option<String>,
    /// Fetch only this bookmark (exact name, can be repeated)
    #[arg(short = 'b', long = "bookmark", value_name = "NAME")]
    bookmarks: Vec<String>,
    /// Don't fetch tags
    #[arg(long)]
    no_tags: bool,
}

/// Which refs a fetch asks for.
#[derive(Default)]
pub struct FetchScope {
    /// Exact bookmark names; empty = all.
    pub bookmarks: Vec<String>,
    pub skip_tags: bool,
}

pub async fn cmd_fetch(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &FetchArgs,
) -> Result<(), CommandError> {
    let mut workspace_command = command.workspace_helper(ui).await?;
    let (name, entry) = load_remote(&workspace_command, args.remote.as_deref())?;
    let options = import_options(ui, &workspace_command)?;
    let scope = FetchScope {
        bookmarks: args.bookmarks.clone(),
        skip_tags: args.no_tags,
    };
    let repo_path = workspace_command.repo_path().to_owned();
    let mut tx = workspace_command.start_transaction();
    let remote = RemoteName::new(&name);
    let fetched = fetch_into(tx.repo_mut(), &repo_path, remote, &entry, &scope, &options).await?;
    print_transfer(ui, &fetched.outcome)?;
    print_git_import_stats(ui, &tx, &fetched.stats)?;
    tx.finish(ui, format!("fetch from shelter remote {name}"))
        .await?;
    drop(fetched.lock);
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

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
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
/// names are ignored.
fn server_bookmarks<'a>(
    refs: &'a [pb::Ref],
    requested: Option<&HashSet<&str>>,
    id_len: usize,
) -> anyhow::Result<BTreeMap<&'a str, CommitId>> {
    let mut bookmarks = BTreeMap::new();
    for r in refs {
        if !is_valid_ref_name(&r.name) {
            bail!("the server sent an invalid bookmark name {:?}", r.name);
        }
        if requested.is_some_and(|requested| !requested.contains(r.name.as_str())) {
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

/// Makes `refs/remotes/<remote>/*` match `bookmarks` (only the `requested`
/// names, if given). Deletions go first so that `a` can turn into `a/b`.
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
        if name == "HEAD" || requested.is_some_and(|requested| !requested.contains(name)) {
            continue;
        }
        current.insert(name.to_owned(), reference.target().into_owned());
    }
    let full_name = |name: &str| -> anyhow::Result<gix::refs::FullName> {
        Ok(format!("{prefix}{name}").try_into()?)
    };
    let mut deletions = Vec::new();
    for name in current
        .keys()
        .filter(|name| !bookmarks.contains_key(name.as_str()))
    {
        deletions.push(RefEdit {
            change: Change::Delete {
                expected: PreviousValue::Any,
                log: RefLog::AndReference,
            },
            name: full_name(name)?,
            deref: false,
        });
    }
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

/// The result of [`fetch_into`].
pub struct Fetched {
    pub stats: GitImportStats,
    pub outcome: FetchOutcome,
    /// Shelter's ref lock. Hold it until the transaction is committed.
    pub lock: FileLock,
}

/// Fetches from `entry` and applies the server's view to `mut_repo` of the
/// repository at `repo_path`.
pub async fn fetch_into(
    mut_repo: &mut MutableRepo,
    repo_path: &Path,
    remote: &RemoteName,
    entry: &RemoteEntry,
    scope: &FetchScope,
    options: &GitImportOptions,
) -> Result<Fetched, CommandError> {
    let client: Client = entry.client().map_err(user_err)?;
    let objects = GitObjects::new(mut_repo.store()).map_err(user_err)?;
    let request = pb::FetchRequest {
        haves: haves(mut_repo)?,
        bookmarks: scope.bookmarks.clone(),
        skip_tags: scope.skip_tags,
        wants: vec![],
        capabilities: vec![CAPABILITY_ABORT_RECORD.to_owned()],
        proposals: vec![],
    };
    let outcome = net(fetch_and_import(&client, &objects, request))
        .await
        .map_err(user_err)?;

    let id_len = mut_repo.store().commit_id_length();
    let view = outcome.header.view.clone().unwrap_or_default();
    let requested: Option<HashSet<&str>> = outcome
        .header
        .partial
        .then(|| scope.bookmarks.iter().map(String::as_str).collect());
    let bookmarks =
        server_bookmarks(&view.bookmarks, requested.as_ref(), id_len).map_err(user_err)?;
    let git_repo = git::get_git_repo(mut_repo.store())?;
    for (name, id) in &bookmarks {
        let is_commit = git_repo
            .find_header(
                gix::ObjectId::try_from(id.as_bytes()).map_err(|err| user_err(err.into()))?,
            )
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
    write_bookmark_refs(&git_repo, remote, &bookmarks, requested.as_ref()).map_err(user_err)?;
    // Bookmarks first: their abandonment then still pins the old tag targets,
    // which the tag import below abandons itself.
    let mut stats = git::import_some_refs(mut_repo, options, |kind, symbol| {
        kind == GitRefKind::Bookmark
            && symbol.remote == remote
            && requested
                .as_ref()
                .is_none_or(|requested| requested.contains(symbol.name.as_str()))
    })
    .await?;
    if !scope.skip_tags {
        let changed_tags =
            diff_tags(remote, mut_repo.view(), &view.tags, id_len).map_err(user_err)?;
        let (abandoned, rewritten) = import_tags(mut_repo, &changed_tags, options).await?;
        stats.abandoned_commits.extend(abandoned);
        stats.rewritten_commit_ids.extend(rewritten);
        stats.changed_remote_tags = changed_tags;
    }
    Ok(Fetched {
        stats,
        outcome,
        lock,
    })
}

/// Remote-tracking tag changes between the view and the server's tags.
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

/// Applies remote tag changes like jj-lib's `git::import_refs`. New tags are
/// tracked. Returns the abandoned commits and the rewritten commit IDs.
async fn import_tags(
    mut_repo: &mut MutableRepo,
    changed_tags: &[GitImportRefUpdate],
    options: &GitImportOptions,
) -> Result<(Vec<Commit>, HashSet<CommitId>), CommandError> {
    let mut old_referenced_heads = Vec::new();
    let mut new_referenced_heads = Vec::new();
    for update in changed_tags {
        old_referenced_heads.extend(update.old_remote_ref.target.added_ids().cloned());
        new_referenced_heads.extend(update.new_target.added_ids().cloned());
    }
    let old_visible_heads: Vec<CommitId> = mut_repo.view().heads().iter().cloned().collect();

    let mut head_commits = Vec::new();
    for update in changed_tags {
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

    for update in changed_tags {
        let symbol = update.symbol.as_ref();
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

    let any_old_referenced = !old_referenced_heads.is_empty();
    let any_new_referenced = !new_referenced_heads.is_empty();
    let old_visible_heads = RevsetExpression::commits(old_visible_heads);
    let old_referenced_heads = RevsetExpression::commits(old_referenced_heads);
    let new_referenced_heads = RevsetExpression::commits(new_referenced_heads);
    let mut abandoned_commits = if options.abandon_unreachable_commits && any_old_referenced {
        abandon_unreachable_commits(mut_repo, &old_referenced_heads).await?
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

/// Abandons commits that were only reachable from old remote ref targets.
async fn abandon_unreachable_commits(
    mut_repo: &mut MutableRepo,
    hidable_heads: &Arc<ResolvedRevsetExpression>,
) -> Result<Vec<Commit>, CommandError> {
    let pinned_expression = RevsetExpression::union_all(&[
        RevsetExpression::commits(pinned_commit_ids(mut_repo.view())),
        RevsetExpression::commits(remotely_pinned_commit_ids(mut_repo.view()))
            .intersection(&RevsetExpression::visible_heads().ancestors()),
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
