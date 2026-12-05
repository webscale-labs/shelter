//! `shl push`: pushing bookmarks to a Shelter remote.
//!
//! Bookmark selection, classification and commit checks mirror `jj git push`.
//! Every bookmark update is a compare-and-swap: the expected server value is
//! the remote-tracking bookmark (`name@remote`), i.e. what this repo last saw
//! on the server ("force-with-lease" semantics).
//!
//! Bookmarks created by `--change`/`--named`, commits re-signed by
//! `git.sign-on-push` and the final `name@remote` updates are part of one jj
//! transaction that is only committed once the server accepted the push. The
//! `name@remote` updates are exported to the Git refs
//! `refs/remotes/<remote>/<name>` before that commit.

use std::collections::HashMap;
use std::collections::HashSet;
use std::future;
use std::io;
use std::io::Write as _;
use std::iter;
use std::sync::Arc;

use bytes::Bytes;
use clap::ArgGroup;
use futures::StreamExt as _;
use futures::TryStreamExt as _;
use futures::future::try_join_all;
use indexmap::IndexSet;
use itertools::Itertools as _;
use jj_cli::cli_util::CommandHelper;
use jj_cli::cli_util::RevisionArg;
use jj_cli::cli_util::WorkspaceCommandHelper;
use jj_cli::cli_util::WorkspaceCommandTransaction;
use jj_cli::cli_util::has_tracked_remote_bookmarks;
use jj_cli::cli_util::short_change_hash;
use jj_cli::cli_util::short_commit_hash;
use jj_cli::command_error::CommandError;
use jj_cli::command_error::cli_error;
use jj_cli::command_error::cli_error_with_message;
use jj_cli::command_error::user_error;
use jj_cli::command_error::user_error_with_message;
use jj_cli::revset_util::parse_bookmark_name;
use jj_cli::revset_util::parse_union_name_patterns;
use jj_cli::ui::Ui;
use jj_lib::backend::ChangeId;
use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::index::IndexResult;
use jj_lib::merge::Diff;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::op_store::RemoteRef;
use jj_lib::op_store::RemoteRefState;
use jj_lib::ref_name::RefName;
use jj_lib::ref_name::RefNameBuf;
use jj_lib::ref_name::RemoteName;
use jj_lib::ref_name::RemoteRefSymbol;
use jj_lib::refs::LocalAndRemoteRef;
use jj_lib::refs::RefPushAction;
use jj_lib::refs::classify_ref_push_action;
use jj_lib::repo::Repo;
use jj_lib::revset::RemoteRefSymbolExpression;
use jj_lib::revset::ResolvedRevsetExpression;
use jj_lib::revset::RevsetContainingFn;
use jj_lib::revset::RevsetEvaluationError;
use jj_lib::revset::RevsetExpression;
use jj_lib::revset::RevsetStreamExt as _;
use jj_lib::revset::UserRevsetExpression;
use jj_lib::rewrite::CommitRewriter;
use jj_lib::signing::SignBehavior;
use jj_lib::str_util::StringExpression;
use jj_lib::view::View;
use shelter_proto::pb;
use shelter_proto::pb::ref_update_result::Outcome;
use shelter_proto::refs::find_ref;
use shelter_proto::walk::Planner;

use crate::client::Client;
use crate::client::is_server_error;
use crate::client_id;
use crate::convert;
use crate::fetch::human_bytes;
use crate::load_remote;
use crate::objects::BuiltPack;
use crate::objects::GitObjects;
use crate::objects::build_packs;
use crate::objects::check_reproducible;
use crate::pending::PendingPacks;
use crate::remotes;
use crate::remotes::RemoteEntry;
use crate::remotes::RemotesFile;
use crate::runtime::net;
use crate::user_err;

/// Push bookmarks to a Shelter remote
///
/// By default, pushes tracked bookmarks pointing to
/// `remote_bookmarks(remote=<remote>)..@`. Use `--bookmark` to push specific
/// bookmarks, `--all` to push all bookmarks, and `--change`/`--named` to
/// create bookmarks for revisions and push them.
///
/// A bookmark is only updated on the server if the server's bookmark still
/// is where this repository last saw it (like `git push
/// --force-with-lease`). Otherwise, run `shl fetch` and try again.
#[derive(clap::Args, Clone, Debug)]
#[command(group(ArgGroup::new("specific").multiple(true)))]
#[command(group(ArgGroup::new("what").conflicts_with("specific")))]
pub struct PushArgs {
    /// The Shelter remote to push to (default: the only remote, or `origin`)
    #[arg(long)]
    remote: Option<String>,
    /// Push only this bookmark, or bookmarks matching a pattern (can be
    /// repeated)
    ///
    /// By default, the pattern matches bookmark names with glob syntax. Other
    /// jj string pattern syntax works too. A bookmark that isn't tracking
    /// anything yet starts tracking the remote bookmark.
    #[arg(long, short, group = "specific")]
    bookmark: Vec<String>,
    /// Push all bookmarks, including new ones (deletions need `--deleted`)
    #[arg(long, group = "what")]
    all: bool,
    /// Push all tracked bookmarks (deletions need `--deleted`)
    #[arg(long, group = "what")]
    tracked: bool,
    /// Push all deleted bookmarks
    ///
    /// Only tracked bookmarks can be deleted on the remote.
    #[arg(long, conflicts_with = "specific")]
    deleted: bool,
    /// Allow pushing commits with empty descriptions
    #[arg(long)]
    allow_empty_description: bool,
    /// Allow pushing commits that are private (`git.private-commits`)
    #[arg(long)]
    allow_private: bool,
    /// Allow pushing conflicted commits to the remote's default bookmark
    ///
    /// Conflicted commits pushed to other bookmarks only cause a warning.
    #[arg(long)]
    allow_conflicts: bool,
    /// Push bookmarks pointing to these commits (can be repeated)
    #[arg(
        long = "revision",
        short,
        group = "specific",
        value_name = "REVSETS",
        alias = "revisions"
    )]
    revisions: Vec<RevisionArg>,
    /// Push this commit by creating a bookmark (can be repeated)
    ///
    /// The bookmark name comes from the `templates.git_push_bookmark` setting
    /// (default: `"push-" ++ change_id.short()`).
    #[arg(long, short, group = "specific", value_name = "REVSETS")]
    change: Vec<RevisionArg>,
    /// Create a new bookmark NAME at REVISION and push it, e.g.
    /// `--named myfeature=@`
    #[arg(long, group = "specific", value_name = "NAME=REVISION")]
    named: Vec<String>,
    /// Only show what would change on the remote
    #[arg(long)]
    dry_run: bool,
}

type BookmarkUpdates = Vec<(RefNameBuf, Diff<Option<CommitId>>)>;

/// Commits older than this many predecessors are not used as delta hints.
const MAX_HINT_COMMITS: usize = 10_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BookmarkMoveDirection {
    Forward,
    Backward,
    Sideways,
}

pub async fn cmd_push(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &PushArgs,
) -> Result<(), CommandError> {
    if command.global_args().no_integrate_operation {
        return Err(cli_error(
            "--no-integrate-operation is not respected; use --dry-run",
        ));
    }
    let mut workspace_command = command.workspace_helper(ui).await?;
    let (remote_name, mut entry) = load_remote(&workspace_command, args.remote.as_deref())?;
    let repo_path = workspace_command.repo_path().to_owned();
    let remote = RemoteName::new(&remote_name);

    let mut tx = workspace_command.start_transaction();
    let (mut updates, tx_description) = select_updates(ui, &mut tx, remote, args).await?;
    if updates.is_empty() {
        writeln!(ui.status(), "Nothing changed.")?;
        return Ok(());
    }

    check_conflicts(ui, &tx, remote, &entry, &updates, args.allow_conflicts).await?;

    if !args.dry_run && tx.settings().get_bool("git.sign-on-push")? {
        let to_push = ready_to_push_revset_expression(&tx, remote, &updates);
        updates = sign_commits_before_push(ui, &mut tx, to_push, updates).await?;
    }

    if let Some(mut formatter) = ui.status_formatter() {
        writeln!(formatter, "Changes to push to {}:", remote.as_symbol())?;
        print_commits_ready_to_push(formatter.as_mut(), tx.repo(), &updates).await?;
    }

    let client = entry.client().map_err(user_err)?;
    let objects = GitObjects::new(tx.repo().store()).map_err(user_err)?;
    let mut pending = PendingPacks::load(&repo_path, &remote_name).map_err(user_err)?;
    let server_present = server_present_commits(tx.repo(), &client, remote, &updates).await?;

    let mut retried_too_large = false;
    let mut retried_pending = false;
    let response = loop {
        let plan = plan_push(tx.repo(), &objects, &pending, &server_present, &updates).await?;
        if args.dry_run {
            writeln!(
                ui.status(),
                "Would send {} commits ({} objects).",
                plan.commits.len(),
                plan.items.len()
            )?;
            writeln!(ui.status(), "Dry-run requested, not pushing.")?;
            return Ok(());
        }
        check_reproducible(&objects, tx.repo().store(), &plan.commits)
            .await
            .map_err(user_err)?;
        let packs = build_packs(&objects, &plan.items, entry.max_pack_size)
            .await
            .map_err(user_err)?;
        let request = pb::PushRequest {
            packs: plan.pending_packs.clone(),
            bookmarks: updates
                .iter()
                .map(|(name, update)| pb::RefUpdate {
                    name: name.as_str().to_owned(),
                    expected: convert::ref_target_to_pb(&RefTarget::resolved(
                        update.before.clone(),
                    )),
                    new_target: convert::ref_target_to_pb(&RefTarget::resolved(
                        update.after.clone(),
                    )),
                    force: false,
                })
                .collect(),
            tags: vec![],
            description: tx_description.clone(),
            client: client_id(),
            pack: Bytes::new(),
            capabilities: vec![],
            proposals: vec![],
        };
        match send(ui, &client, &entry, packs, request, &updates, &mut pending).await {
            Ok(response) => break response,
            Err(err) if is_server_error(&err, "too_large") && !retried_too_large => {
                retried_too_large = true;
                let info = net(client.server_info()).await.map_err(user_err)?;
                entry.set_limits(&info);
                let mut remotes = RemotesFile::load(&repo_path).map_err(user_err)?;
                if let Some(stored) = remotes.remotes.get_mut(&remote_name) {
                    stored.set_limits(&info);
                    remotes.save(&repo_path).map_err(user_err)?;
                }
                writeln!(
                    ui.warning_default(),
                    "The server's size limits changed; retrying with the new limits."
                )?;
            }
            Err(err)
                if (is_server_error(&err, "unknown_pack")
                    || is_server_error(&err, "missing_object"))
                    && !plan.reused.is_empty()
                    && !retried_pending =>
            {
                retried_pending = true;
                pending.remove(&plan.reused).map_err(user_err)?;
                writeln!(
                    ui.warning_default(),
                    "The server no longer has packs uploaded by an earlier push; sending them again."
                )?;
            }
            Err(err) => return Err(user_err(err)),
        }
    };

    if response.accepted {
        let view_updates = updates
            .iter()
            .map(|(name, update)| (name.clone(), RefTarget::resolved(update.after.clone())))
            .collect_vec();
        let lock = remotes::lock_refs(&repo_path)?;
        for (name, target) in view_updates {
            let remote_ref = if target.is_absent() {
                RemoteRef::absent()
            } else {
                RemoteRef {
                    target,
                    state: RemoteRefState::Tracked,
                }
            };
            tx.repo_mut()
                .set_remote_bookmark(name.to_remote_symbol(remote), remote_ref);
        }
        pending.clear().map_err(user_err)?;
        remotes::export_bookmarks(tx.repo_mut(), remote).map_err(|err| {
            err.hinted(format!(
                "The server accepted the push. Run `shl fetch --remote {remote_name}` to update \
                 the remote-tracking bookmarks."
            ))
        })?;
        tx.finish(ui, tx_description).await?;
        drop(lock);
        writeln!(
            ui.status(),
            "Pushed to {} (server operation {}).",
            entry.url,
            response.op_seq
        )?;
        return Ok(());
    }

    report_rejection(
        ui,
        tx.repo().store().commit_id_length(),
        &updates,
        &response,
    )?;
    let message = if response.message.is_empty() {
        "Push rejected by the server".to_owned()
    } else {
        format!("Push rejected by the server: {}", response.message)
    };
    Err(user_error(message))
}

/// Selects bookmark updates like `jj git push`. Bookmarks created by
/// `--change`/`--named` are added to `tx`.
async fn select_updates(
    ui: &Ui,
    tx: &mut WorkspaceCommandTransaction<'_>,
    remote: &RemoteName,
    args: &PushArgs,
) -> Result<(BookmarkUpdates, String), CommandError> {
    let mut updates: BookmarkUpdates = vec![];
    let tx_description;
    if args.all || args.tracked || args.deleted {
        let view = tx.repo().view();
        let mut validator = CommitsValidator::new(ui, tx.base_workspace_helper(), remote, args)?;
        for (name, targets) in view.local_remote_bookmarks(remote) {
            let (allow_new, allow_delete) = if args.all {
                (true, args.deleted)
            } else if args.tracked {
                if !targets.remote_ref.is_tracked() {
                    continue;
                }
                (false, args.deleted)
            } else {
                if targets.local_target.is_present() {
                    continue;
                }
                (false, true)
            };
            let remote_symbol = name.to_remote_symbol(remote);
            match classify_bookmark_update(remote_symbol, targets, allow_new, allow_delete) {
                Ok(Some(update)) => match validator.validate_update(&update).await? {
                    Ok(()) => updates.push((name.to_owned(), update)),
                    Err(reason) => reason.print(ui, tx.base_workspace_helper(), name)?,
                },
                Ok(None) => {}
                Err(reason) => reason.print(ui)?,
            }
        }
        let what = if args.all {
            "all bookmarks"
        } else if args.tracked {
            "all tracked bookmarks"
        } else {
            "all deleted bookmarks"
        };
        tx_description = format!("push {what} to shelter remote {}", remote.as_symbol());
        return Ok((updates, tx_description));
    }

    let mut seen: HashSet<RefNameBuf> = HashSet::new();
    // --change and --named don't move existing bookmarks, so the selections
    // below can't pick up stale state.
    let change_bookmark_names = create_change_bookmarks(ui, tx, &args.change).await?;
    let named_bookmark_commits = try_join_all(args.named.iter().map(|arg| async {
        let (name, revision_arg) = parse_named_bookmark(arg)?;
        let commit = tx
            .base_workspace_helper()
            .resolve_single_rev(ui, &revision_arg)
            .await?;
        Ok::<_, CommandError>((name, commit))
    }))
    .await?;
    for (name, commit) in &named_bookmark_commits {
        ensure_new_bookmark_name(tx.repo(), name)?;
        tx.repo_mut()
            .set_local_bookmark_target(name, RefTarget::normal(commit.id().clone()));
    }
    let created = change_bookmark_names
        .iter()
        .chain(named_bookmark_commits.iter().map(|(name, _)| name));
    for name in created {
        if !seen.insert(name.clone()) {
            continue;
        }
        let view = tx.repo().view();
        let remote_symbol = name.to_remote_symbol(remote);
        let targets = LocalAndRemoteRef {
            local_target: view.get_local_bookmark(name),
            remote_ref: view.get_remote_bookmark(remote_symbol),
        };
        match classify_bookmark_update(remote_symbol, targets, true, false) {
            Ok(Some(update)) => updates.push((name.clone(), update)),
            Ok(None) => writeln!(
                ui.status(),
                "Bookmark {remote_symbol} already matches {}",
                name.as_symbol()
            )?,
            Err(reason) => return Err(reason.into()),
        }
    }

    let view = tx.repo().view();
    for (name, targets) in find_bookmarks_to_push(ui, view, &args.bookmark, remote)? {
        if !seen.insert(name.to_owned()) {
            continue;
        }
        let remote_symbol = name.to_remote_symbol(remote);
        // The user named the bookmark, so their intent is clear: allow
        // creating and deleting it.
        let allow_new = !has_tracked_remote_bookmarks(tx.repo(), name);
        match classify_bookmark_update(remote_symbol, targets, allow_new, true) {
            Ok(Some(update)) => updates.push((name.to_owned(), update)),
            Ok(None) => writeln!(
                ui.status(),
                "Bookmark {remote_symbol} already matches {}",
                name.as_symbol()
            )?,
            Err(reason) => return Err(reason.into()),
        }
    }

    let mut validator = CommitsValidator::new(ui, tx.base_workspace_helper(), remote, args)?;
    // Explicitly named bookmarks that can't be pushed are errors.
    let new_heads = updates
        .iter()
        .filter_map(|(_, update)| update.after.clone())
        .collect_vec();
    validator
        .validate_commits(&new_heads)
        .await?
        .map_err(|reason| reason.to_command_error(tx.base_workspace_helper()))?;

    let use_default_revset = args.bookmark.is_empty()
        && args.change.is_empty()
        && args.revisions.is_empty()
        && args.named.is_empty();
    let target_revisions = if use_default_revset {
        find_default_target_revisions(ui, tx.base_workspace_helper(), remote).await?
    } else {
        find_target_revisions(ui, tx.base_workspace_helper(), &args.revisions).await?
    };
    for (name, targets) in tx.base_repo().view().local_remote_bookmarks(remote) {
        if !targets
            .local_target
            .added_ids()
            .any(|id| target_revisions.contains(id))
            || seen.contains(name)
        {
            continue;
        }
        seen.insert(name.to_owned());
        let remote_symbol = name.to_remote_symbol(remote);
        match classify_bookmark_update(remote_symbol, targets, false, false) {
            Ok(Some(update)) => match validator.validate_update(&update).await? {
                Ok(()) => updates.push((name.to_owned(), update)),
                Err(reason) => reason.print(ui, tx.base_workspace_helper(), name)?,
            },
            Ok(None) => {}
            Err(reason) => reason.print(ui)?,
        }
    }

    tx_description = match updates.as_slice() {
        [(name, _)] => format!(
            "push bookmark {} to shelter remote {}",
            name.as_symbol(),
            remote.as_symbol()
        ),
        _ => format!(
            "push bookmarks {} to shelter remote {}",
            updates.iter().map(|(name, _)| name.as_symbol()).join(", "),
            remote.as_symbol()
        ),
    };
    Ok((updates, tx_description))
}

struct RejectedRefUpdateReason {
    message: String,
    hint: Option<String>,
}

impl RejectedRefUpdateReason {
    fn print(&self, ui: &Ui) -> io::Result<()> {
        writeln!(ui.warning_default(), "{}", self.message)?;
        if let Some(hint) = &self.hint {
            writeln!(ui.hint_default(), "{hint}")?;
        }
        Ok(())
    }
}

impl From<RejectedRefUpdateReason> for CommandError {
    fn from(reason: RejectedRefUpdateReason) -> Self {
        let mut err = user_error(reason.message);
        err.extend_hints(reason.hint);
        err
    }
}

fn classify_bookmark_update(
    remote_symbol: RemoteRefSymbol<'_>,
    targets: LocalAndRemoteRef,
    allow_new: bool,
    allow_delete: bool,
) -> Result<Option<Diff<Option<CommitId>>>, RejectedRefUpdateReason> {
    match classify_ref_push_action(targets) {
        RefPushAction::AlreadyMatches => Ok(None),
        RefPushAction::LocalConflicted => Err(RejectedRefUpdateReason {
            message: format!("Bookmark {} is conflicted", remote_symbol.name.as_symbol()),
            hint: Some(
                "Run `jj bookmark list` to inspect, and use `jj bookmark set` to fix it up."
                    .to_owned(),
            ),
        }),
        RefPushAction::RemoteConflicted => Err(RejectedRefUpdateReason {
            message: format!("Bookmark {remote_symbol} is conflicted"),
            hint: Some("Run `shl fetch` to update the conflicted remote bookmark.".to_owned()),
        }),
        RefPushAction::RemoteUntracked => Err(RejectedRefUpdateReason {
            message: format!("Non-tracking remote bookmark {remote_symbol} exists"),
            hint: Some(format!(
                "Run `jj bookmark track {remote_symbol}` to import the remote bookmark."
            )),
        }),
        RefPushAction::Update(_) if !targets.remote_ref.is_tracked() && !allow_new => {
            Err(RejectedRefUpdateReason {
                message: format!("Refusing to create new remote bookmark {remote_symbol}"),
                hint: Some(format!(
                    "Run `jj bookmark track {remote_symbol}` and try again."
                )),
            })
        }
        RefPushAction::Update(update) if update.after.is_none() && !allow_delete => {
            Err(RejectedRefUpdateReason {
                message: format!(
                    "Refusing to push deleted bookmark {}",
                    remote_symbol.name.as_symbol()
                ),
                hint: Some(
                    "Push deleted bookmarks with --deleted or forget the bookmark to suppress \
                     this warning."
                        .to_owned(),
                ),
            })
        }
        RefPushAction::Update(update) => Ok(Some(update)),
    }
}

struct RejectedCommitReason {
    commit: Commit,
    message: String,
    hint: Option<String>,
}

impl RejectedCommitReason {
    fn print(
        &self,
        ui: &Ui,
        workspace_helper: &WorkspaceCommandHelper,
        name: &RefName,
    ) -> io::Result<()> {
        writeln!(
            ui.warning_default(),
            "Won't push bookmark {}: commit {} {}",
            name.as_symbol(),
            short_commit_hash(self.commit.id()),
            self.message,
        )?;
        if let Some(mut formatter) = ui.status_formatter() {
            write!(formatter, "  ")?;
            workspace_helper.write_commit_summary(formatter.as_mut(), &self.commit)?;
            writeln!(formatter)?;
        }
        if let Some(hint) = &self.hint {
            writeln!(ui.hint_default(), "{hint}")?;
        }
        Ok(())
    }

    fn to_command_error(&self, workspace_helper: &WorkspaceCommandHelper) -> CommandError {
        let mut error = user_error(format!(
            "Won't push commit {} since it {}",
            short_commit_hash(self.commit.id()),
            self.message,
        ));
        error.add_formatted_hint_with(|formatter| {
            write!(formatter, "Rejected commit: ")?;
            workspace_helper.write_commit_summary(formatter, &self.commit)?;
            Ok(())
        });
        error.extend_hints(self.hint.clone());
        error
    }
}

/// Checks that the commits a bookmark update would publish have
/// descriptions and aren't private.
struct CommitsValidator<'repo> {
    repo: &'repo dyn Repo,
    known_heads: Vec<CommitId>,
    immutable_heads: Arc<ResolvedRevsetExpression>,
    private_commits: Option<(String, Box<RevsetContainingFn<'repo>>)>,
    allow_empty_description: bool,
}

impl<'repo> CommitsValidator<'repo> {
    fn new(
        ui: &Ui,
        workspace_helper: &'repo WorkspaceCommandHelper,
        remote: &RemoteName,
        args: &PushArgs,
    ) -> Result<Self, CommandError> {
        let repo = workspace_helper.repo().as_ref();
        let known_heads = repo
            .view()
            .remote_bookmarks(remote)
            .flat_map(|(_, old_head)| old_head.target.added_ids())
            .cloned()
            .collect();
        let immutable_heads = workspace_helper
            .attach_revset_evaluator(workspace_helper.env().immutable_heads_expression().clone())
            .resolve()?;
        let private_commits = if args.allow_private {
            None
        } else {
            let revset_str = workspace_helper
                .settings()
                .get_string("git.private-commits")?;
            let is_private = workspace_helper
                .parse_revset(ui, &RevisionArg::from(revset_str.clone()))?
                .evaluate()?
                .containing_fn();
            Some((revset_str, is_private))
        };
        Ok(Self {
            repo,
            known_heads,
            immutable_heads,
            private_commits,
            allow_empty_description: args.allow_empty_description,
        })
    }

    async fn validate_update(
        &mut self,
        update: &Diff<Option<CommitId>>,
    ) -> Result<Result<(), RejectedCommitReason>, RevsetEvaluationError> {
        self.validate_commits(update.after.as_slice()).await
    }

    async fn validate_commits(
        &mut self,
        new_heads: &[CommitId],
    ) -> Result<Result<(), RejectedCommitReason>, RevsetEvaluationError> {
        let new_commits = RevsetExpression::commits(self.known_heads.clone())
            .union(&self.immutable_heads)
            .range(&RevsetExpression::commits(new_heads.to_vec()));
        let mut commit_stream = new_commits
            .evaluate(self.repo)?
            .stream()
            .commits(self.repo.store());
        while let Some(commit) = commit_stream.try_next().await? {
            let mut reasons = vec![];
            let mut hint = None;
            if commit.description().is_empty() && !self.allow_empty_description {
                reasons.push("has no description");
            }
            if let Some((revset_str, is_private)) = &self.private_commits
                && is_private(commit.id()).await?
            {
                reasons.push("is private");
                hint = Some(format!("Configured git.private-commits: '{revset_str}'"));
            }
            if reasons.is_empty() {
                continue;
            }
            return Ok(Err(RejectedCommitReason {
                commit,
                message: reasons.join(" and "),
                hint,
            }));
        }
        self.known_heads.extend(new_heads.iter().cloned());
        Ok(Ok(()))
    }
}

/// Warns about conflicted commits being pushed. Pushing them to the
/// remote's default bookmark (what clones check out) needs
/// `--allow-conflicts`.
async fn check_conflicts(
    ui: &Ui,
    tx: &WorkspaceCommandTransaction<'_>,
    remote: &RemoteName,
    entry: &RemoteEntry,
    updates: &BookmarkUpdates,
    allow_conflicts: bool,
) -> Result<(), CommandError> {
    let workspace_helper = tx.base_workspace_helper();
    let repo = tx.repo();
    let known_heads = repo
        .view()
        .remote_bookmarks(remote)
        .flat_map(|(_, remote_ref)| remote_ref.target.added_ids())
        .cloned()
        .collect_vec();
    let immutable_heads = workspace_helper
        .attach_revset_evaluator(workspace_helper.env().immutable_heads_expression().clone())
        .resolve()?;
    let base = RevsetExpression::commits(known_heads).union(&immutable_heads);
    let mut warned = HashSet::new();
    for (name, update) in updates {
        let Some(head) = &update.after else {
            continue;
        };
        let mut commits = base
            .range(&RevsetExpression::commits(vec![head.clone()]))
            .evaluate(repo)?
            .stream()
            .commits(repo.store());
        while let Some(commit) = commits.try_next().await? {
            if !commit.has_conflict() {
                continue;
            }
            if name.as_str() == entry.default_bookmark && !allow_conflicts {
                let mut error = user_error(format!(
                    "Won't push conflicted commit {} to {}, the remote's default bookmark",
                    short_commit_hash(commit.id()),
                    name.as_symbol()
                ));
                error.add_formatted_hint_with(|formatter| {
                    write!(formatter, "Conflicted commit: ")?;
                    tx.write_commit_summary(formatter, &commit)?;
                    Ok(())
                });
                error.add_hint("Resolve the conflicts first, or pass --allow-conflicts.");
                return Err(error);
            }
            if warned.insert(commit.id().clone()) {
                writeln!(
                    ui.warning_default(),
                    "Pushing conflicted commit {} (bookmark {})",
                    short_commit_hash(commit.id()),
                    name.as_symbol()
                )?;
            }
        }
    }
    Ok(())
}

fn ready_to_push_revset_expression(
    tx: &WorkspaceCommandTransaction,
    remote: &RemoteName,
    updates: &BookmarkUpdates,
) -> Arc<UserRevsetExpression> {
    let workspace_helper = tx.base_workspace_helper();
    let repo = workspace_helper.repo();
    let new_heads = updates
        .iter()
        .filter_map(|(_, update)| update.after.clone())
        .collect_vec();
    let old_heads = repo
        .view()
        .remote_bookmarks(remote)
        .flat_map(|(_, old_head)| old_head.target.added_ids())
        .cloned()
        .collect_vec();
    RevsetExpression::commits(old_heads)
        .union(workspace_helper.env().immutable_heads_expression())
        .range(&RevsetExpression::commits(new_heads))
}

/// Signs the user's unsigned commits about to be pushed
/// (`git.sign-on-push`), like `jj git push`. Returns the updates pointing to
/// the rewritten commits.
async fn sign_commits_before_push(
    ui: &Ui,
    tx: &mut WorkspaceCommandTransaction<'_>,
    commits_to_push: Arc<UserRevsetExpression>,
    updates: BookmarkUpdates,
) -> Result<BookmarkUpdates, CommandError> {
    let mut sign_settings = tx.settings().sign_settings();
    sign_settings.behavior = SignBehavior::Own;
    let commit_ids: IndexSet<CommitId> = tx
        .base_workspace_helper()
        .attach_revset_evaluator(commits_to_push)
        .evaluate_to_commits()?
        .try_filter(|commit| {
            future::ready(!commit.is_signed() && sign_settings.should_sign(commit.store_commit()))
        })
        .map_ok(|commit| commit.id().clone())
        .try_collect()
        .await?;
    if commit_ids.is_empty() {
        return Ok(updates);
    }

    let mut old_to_new: HashMap<CommitId, CommitId> = HashMap::new();
    let mut num_rebased_descendants = 0;
    tx.repo_mut()
        .transform_descendants(
            commit_ids.iter().cloned().collect_vec(),
            async |rewriter: CommitRewriter<'_>| {
                let old_commit_id = rewriter.old_commit().id().clone();
                let commit = if commit_ids.contains(&old_commit_id) {
                    rewriter
                        .reparent()
                        .set_sign_behavior(sign_settings.behavior)
                        .write()
                        .await?
                } else {
                    num_rebased_descendants += 1;
                    rewriter.reparent().write().await?
                };
                old_to_new.insert(old_commit_id, commit.id().clone());
                Ok(())
            },
        )
        .await?;

    let updates = updates
        .into_iter()
        .map(|(name, Diff { before, after })| {
            let after = after.map(|id| old_to_new.get(&id).cloned().unwrap_or(id));
            (name, Diff { before, after })
        })
        .collect();
    if let Some(mut formatter) = ui.status_formatter() {
        writeln!(
            formatter,
            "Updated signatures of {} commits.",
            commit_ids.len()
        )?;
        if num_rebased_descendants > 0 {
            writeln!(
                formatter,
                "Rebased {num_rebased_descendants} descendant commits."
            )?;
        }
    }
    Ok(updates)
}

async fn print_commits_ready_to_push(
    formatter: &mut dyn jj_cli::formatter::Formatter,
    repo: &dyn Repo,
    updates: &BookmarkUpdates,
) -> Result<(), CommandError> {
    let to_direction =
        async |old: &CommitId, new: &CommitId| -> IndexResult<BookmarkMoveDirection> {
            if repo.index().is_ancestor(old, new).await? {
                Ok(BookmarkMoveDirection::Forward)
            } else if repo.index().is_ancestor(new, old).await? {
                Ok(BookmarkMoveDirection::Backward)
            } else {
                Ok(BookmarkMoveDirection::Sideways)
            }
        };
    for (name, update) in updates {
        let description = match (&update.before, &update.after) {
            (Some(old), Some(new)) => {
                let direction = match to_direction(old, new).await? {
                    BookmarkMoveDirection::Forward => "forward",
                    BookmarkMoveDirection::Backward => "backward",
                    BookmarkMoveDirection::Sideways => "sideways",
                };
                format!(
                    "move {direction} from {} to {}",
                    short_commit_hash(old),
                    short_commit_hash(new)
                )
            }
            (Some(old), None) => format!("delete from {}", short_commit_hash(old)),
            (None, Some(new)) => format!("add to {}", short_commit_hash(new)),
            (None, None) => continue,
        };
        writeln!(
            formatter,
            "  bookmark: {} [{description}]",
            name.as_symbol()
        )?;
    }
    Ok(())
}

fn ensure_new_bookmark_name(repo: &dyn Repo, name: &RefName) -> Result<(), CommandError> {
    let symbol = name.as_symbol();
    if repo.view().get_local_bookmark(name).is_present() {
        return Err(
            user_error(format!("Bookmark already exists: {symbol}")).hinted(format!(
                "Use 'jj bookmark move' to move it, and 'shl push -b {symbol}' to push it"
            )),
        );
    }
    if has_tracked_remote_bookmarks(repo, name) {
        return Err(user_error(format!(
            "Tracked remote bookmarks exist for deleted bookmark: {symbol}"
        ))
        .hinted(format!(
            "Use `jj bookmark set` to recreate the local bookmark. Run `jj bookmark untrack \
             {symbol}` to disassociate them."
        )));
    }
    Ok(())
}

fn parse_named_bookmark(name_revision: &str) -> Result<(RefNameBuf, RevisionArg), CommandError> {
    let hint = "For example, `--named myfeature=@` is valid syntax";
    let Some((name_str, revision_str)) = name_revision.split_once('=') else {
        return Err(cli_error(format!(
            "Argument '{name_revision}' must include '=' and have the form NAME=REVISION"
        ))
        .hinted(hint));
    };
    if name_str.is_empty() || revision_str.is_empty() {
        return Err(cli_error(format!(
            "Argument '{name_revision}' must have the form NAME=REVISION, with both NAME and \
             REVISION non-empty"
        ))
        .hinted(hint));
    }
    let name = parse_bookmark_name(name_str).map_err(|err| {
        cli_error_with_message(
            format!("Could not parse '{name_str}' as a bookmark name"),
            err,
        )
        .hinted(hint)
    })?;
    Ok((name, RevisionArg::from(revision_str.to_owned())))
}

/// Creates bookmarks named by `templates.git_push_bookmark` for `--change`.
async fn create_change_bookmarks(
    ui: &Ui,
    tx: &mut WorkspaceCommandTransaction<'_>,
    changes: &[RevisionArg],
) -> Result<Vec<RefNameBuf>, CommandError> {
    if changes.is_empty() {
        return Ok(vec![]);
    }
    let all_commits = try_join_all(
        tx.base_workspace_helper()
            .resolve_some_revsets(ui, changes)
            .await?
            .iter()
            .map(|id| tx.repo().store().get_commit_async(id)),
    )
    .await?;
    let bookmark_names: Vec<RefNameBuf> = {
        let template_text = tx.settings().get_string("templates.git_push_bookmark")?;
        let template = tx.parse_commit_template(ui, &template_text)?;
        all_commits
            .iter()
            .map(|commit| {
                let output = template.format_plain_text(commit);
                let name = String::from_utf8(output).map_err(|err| {
                    user_error_with_message("Invalid character in bookmark name", err.utf8_error())
                })?;
                if name.is_empty() {
                    return Err(user_error("Empty bookmark name generated"));
                }
                Ok(RefNameBuf::from(name))
            })
            .try_collect()?
    };
    for (commit, name) in iter::zip(&all_commits, &bookmark_names) {
        let target = RefTarget::normal(commit.id().clone());
        if tx.repo().view().get_local_bookmark(name) == &target {
            continue;
        }
        ensure_new_bookmark_name(tx.repo(), name)?;
        writeln!(
            ui.status(),
            "Creating bookmark {} for revision {}",
            name.as_symbol(),
            short_change_hash(commit.change_id())
        )?;
        tx.repo_mut().set_local_bookmark_target(name, target);
    }
    Ok(bookmark_names)
}

fn find_bookmarks_to_push<'a>(
    ui: &Ui,
    view: &'a View,
    bookmark_patterns: &[String],
    remote: &RemoteName,
) -> Result<Vec<(&'a RefName, LocalAndRemoteRef<'a>)>, CommandError> {
    if bookmark_patterns.is_empty() {
        return Ok(vec![]);
    }
    let bookmark_expr = parse_union_name_patterns(ui, bookmark_patterns)?;
    let bookmark_matcher = bookmark_expr.to_matcher();
    let matching = view
        .local_remote_bookmarks_matching(&bookmark_matcher, remote)
        .filter(|(_, targets)| {
            // An absent local bookmark with an untracked remote isn't a
            // deletion.
            targets.local_target.is_present() || targets.remote_ref.is_tracked()
        })
        .collect();
    let mut unmatched_names = bookmark_expr
        .exact_strings()
        .map(RefName::new)
        .filter(|&name| {
            let symbol = name.to_remote_symbol(remote);
            view.get_local_bookmark(name).is_absent()
                && !view.get_remote_bookmark(symbol).is_tracked()
        })
        .peekable();
    if unmatched_names.peek().is_some() {
        writeln!(
            ui.warning_default(),
            "No matching bookmarks for names: {}",
            unmatched_names.map(|name| name.as_symbol()).join(", ")
        )?;
    }
    Ok(matching)
}

async fn find_default_target_revisions(
    ui: &Ui,
    workspace_command: &WorkspaceCommandHelper,
    remote: &RemoteName,
) -> Result<HashSet<CommitId>, CommandError> {
    // remote_bookmarks(remote=<remote>)..@
    let workspace_name = workspace_command.workspace_name();
    let expression = RevsetExpression::remote_bookmarks(
        RemoteRefSymbolExpression {
            name: StringExpression::all(),
            remote: StringExpression::exact(remote),
        },
        None,
    )
    .range(&RevsetExpression::working_copy(workspace_name.to_owned()))
    .intersection(&RevsetExpression::bookmarks(StringExpression::all()));
    let commit_ids = workspace_command
        .attach_revset_evaluator(expression)
        .evaluate_to_commit_ids()?
        .peekable();
    let mut commit_ids = std::pin::pin!(commit_ids);
    if commit_ids.as_mut().peek().await.is_none() {
        writeln!(
            ui.warning_default(),
            "No bookmarks found in the default push revset: remote_bookmarks(remote={})..@",
            remote.as_symbol()
        )?;
    }
    Ok(commit_ids.try_collect().await?)
}

async fn find_target_revisions(
    ui: &Ui,
    workspace_command: &WorkspaceCommandHelper,
    revisions: &[RevisionArg],
) -> Result<HashSet<CommitId>, CommandError> {
    let mut revision_commit_ids = HashSet::new();
    for rev_arg in revisions {
        let mut expression = workspace_command.parse_revset(ui, rev_arg)?;
        expression.intersect_with(&RevsetExpression::bookmarks(StringExpression::all()));
        let commit_ids = expression.evaluate_to_commit_ids()?.peekable();
        let mut commit_ids = std::pin::pin!(commit_ids);
        if commit_ids.as_mut().peek().await.is_none() {
            writeln!(
                ui.warning_default(),
                "No bookmarks point to the specified revisions: {rev_arg}"
            )?;
        }
        while let Some(commit_id) = commit_ids.try_next().await? {
            revision_commit_ids.insert(commit_id);
        }
    }
    Ok(revision_commit_ids)
}

async fn evaluate_ids(
    repo: &dyn Repo,
    expression: &Arc<ResolvedRevsetExpression>,
) -> Result<Vec<CommitId>, CommandError> {
    Ok(expression
        .clone()
        .evaluate(repo)?
        .stream()
        .try_collect()
        .await?)
}

/// `ancestors(new heads) ~ ancestors(known) ~ root()`.
fn candidates_expression(
    new_heads: &[CommitId],
    known: &[CommitId],
) -> Arc<ResolvedRevsetExpression> {
    RevsetExpression::commits(new_heads.to_vec())
        .ancestors()
        .minus(&RevsetExpression::commits(known.to_vec()).ancestors())
        .minus(&RevsetExpression::root())
}

/// What the server is known to have, from one `has` call.
struct ServerPresent {
    new_heads: Vec<CommitId>,
    /// This remote's remote-tracking targets that the server has.
    known: Vec<CommitId>,
    /// Commits that are not ancestors of `known`.
    candidates: Vec<CommitId>,
    /// Queried commits the server has.
    present: Vec<CommitId>,
}

/// Asks the server which of this remote's remote-tracking targets and of the
/// commits that might have to be sent it already has.
async fn server_present_commits(
    repo: &dyn Repo,
    client: &Client,
    remote: &RemoteName,
    updates: &BookmarkUpdates,
) -> Result<ServerPresent, CommandError> {
    let new_heads = updates
        .iter()
        .filter_map(|(_, update)| update.after.clone())
        .collect_vec();
    let view = repo.view();
    let mut known = vec![];
    for id in itertools::chain(view.remote_bookmarks(remote), view.remote_tags(remote))
        .flat_map(|(_, remote_ref)| remote_ref.target.added_ids())
        .unique()
    {
        if repo.index().has_id(id)? {
            known.push(id.clone());
        }
    }
    if new_heads.is_empty() {
        return Ok(ServerPresent {
            new_heads,
            known,
            candidates: vec![],
            present: vec![],
        });
    }
    let mut candidates = evaluate_ids(repo, &candidates_expression(&new_heads, &known)).await?;
    let query = known
        .iter()
        .chain(&candidates)
        .unique()
        .cloned()
        .collect_vec();
    let ids = query.iter().map(convert::id_bytes).collect_vec();
    let has = net(client.has(&ids)).await.map_err(user_err)?;
    let present: HashSet<CommitId> = query
        .into_iter()
        .zip(has)
        .filter_map(|(id, has)| has.then_some(id))
        .collect();
    if known.iter().any(|id| !present.contains(id)) {
        // The server lost some of what this repository saw there; only
        // trust what it confirmed.
        known.retain(|id| present.contains(id));
        candidates = evaluate_ids(repo, &candidates_expression(&new_heads, &known)).await?;
    }
    Ok(ServerPresent {
        new_heads,
        known,
        candidates,
        present: present.into_iter().collect(),
    })
}

struct PushPlan {
    /// Commits to send, parents first.
    commits: Vec<CommitId>,
    items: Vec<shelter_proto::walk::PlanItem>,
    /// Earlier uploads whose packs the push names instead of resending.
    pending_packs: Vec<String>,
    /// Indices of those uploads in the pending file.
    reused: Vec<usize>,
}

async fn plan_push(
    repo: &dyn Repo,
    objects: &GitObjects,
    pending: &PendingPacks,
    server: &ServerPresent,
    updates: &BookmarkUpdates,
) -> Result<PushPlan, CommandError> {
    let candidate_set: HashSet<&CommitId> = server.candidates.iter().collect();
    let missing_before_pending = evaluate_ids(
        repo,
        &RevsetExpression::commits(server.candidates.clone())
            .minus(&RevsetExpression::commits(server.present.clone()).ancestors()),
    )
    .await?;
    let missing_set: HashSet<String> = missing_before_pending.iter().map(|id| id.hex()).collect();
    let mut present = server.present.clone();
    let mut pending_packs = vec![];
    let mut reused = vec![];
    for (index, upload) in pending.uploads.iter().enumerate() {
        if !upload.commits.iter().any(|id| missing_set.contains(id)) {
            continue;
        }
        reused.push(index);
        pending_packs.extend(upload.packs.iter().cloned());
        for hex in &upload.commits {
            if let Some(id) = CommitId::try_from_hex(hex)
                && candidate_set.contains(&id)
            {
                present.push(id);
            }
        }
    }

    let missing_expression = RevsetExpression::commits(server.candidates.clone())
        .minus(&RevsetExpression::commits(present).ancestors());
    let mut missing: Vec<(CommitId, ChangeId)> = missing_expression
        .evaluate(repo)?
        .commit_change_ids()
        .try_collect()
        .await?;
    missing.reverse();

    // Earlier versions of the pushed commits (same change ID) that the
    // server has let the planner skip unchanged content after amends and
    // rebases.
    let old_targets: Vec<CommitId> = updates
        .iter()
        .filter_map(|(_, update)| update.before.clone())
        .filter(|id| server.known.contains(id))
        .collect();
    let mut predecessors: HashMap<ChangeId, Vec<Bytes>> = HashMap::new();
    if !old_targets.is_empty() && !missing.is_empty() {
        let replaced = RevsetExpression::commits(old_targets)
            .ancestors()
            .minus(&RevsetExpression::commits(server.new_heads.clone()).ancestors());
        let revset = replaced.evaluate(repo)?;
        let mut stream = revset.commit_change_ids().take(MAX_HINT_COMMITS);
        while let Some((commit_id, change_id)) = stream.try_next().await? {
            predecessors
                .entry(change_id)
                .or_default()
                .push(convert::id_bytes(&commit_id));
        }
    }

    let store = repo.store();
    let mut planner = Planner::new(
        objects,
        convert::id_bytes(store.root_commit_id()),
        convert::id_bytes(store.empty_tree_id()),
    );
    for (id, change_id) in &missing {
        let hints = predecessors
            .get(change_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        planner
            .add_commit_with_hints(&convert::id_bytes(id), hints)
            .await
            .map_err(|err| user_err(err.into()))?;
    }
    Ok(PushPlan {
        commits: missing.into_iter().map(|(id, _)| id).collect(),
        items: planner.into_items(),
        pending_packs,
        reused,
    })
}

fn describe_target(target: &RefTarget) -> String {
    match target.as_normal() {
        Some(id) => short_commit_hash(id),
        None if target.is_absent() => "absent".to_owned(),
        None => "a conflict".to_owned(),
    }
}

fn stale_message(name: &str, actual: &RefTarget, expected: &RefTarget) -> String {
    format!(
        "bookmark {name} moved on the server (to {}) since it was last fetched (at {}); run \
         `shl fetch` first",
        describe_target(actual),
        describe_target(expected)
    )
}

/// Uploads the packs (inline when small enough) and sends the push.
async fn send(
    ui: &Ui,
    client: &Client,
    entry: &RemoteEntry,
    packs: Vec<BuiltPack>,
    mut request: pb::PushRequest,
    updates: &BookmarkUpdates,
    pending: &mut PendingPacks,
) -> anyhow::Result<pb::PushResponse> {
    let total: u64 = packs.iter().map(|pack| pack.bytes.len() as u64).sum();
    let raw_size: u64 = packs.iter().map(|pack| pack.raw_size).sum();
    let commits: usize = packs.iter().map(|pack| pack.commits.len()).sum();
    let objects: usize = packs.iter().map(|pack| pack.objects).sum();
    if !packs.is_empty() {
        writeln!(
            ui.status(),
            "Sending {commits} commits, {objects} objects ({} for {} of content).",
            human_bytes(total),
            human_bytes(raw_size)
        )?;
    }
    if let [pack] = packs.as_slice()
        && total <= entry.max_inline_pack_size
    {
        request.pack = Bytes::from(pack.bytes.clone());
        return net(client.push(&request)).await;
    }
    if !packs.is_empty() {
        // Check the leases before uploading a lot of data.
        let view = net(client.view()).await?;
        let id_len = entry.object_format.object_id_length as usize;
        for (name, update) in updates {
            let actual = find_ref(&view.bookmarks, name.as_str()).and_then(|r| r.target.as_ref());
            let actual = convert::ref_target_from_pb(actual, id_len)?;
            let expected = RefTarget::resolved(update.before.clone());
            if actual != expected && actual != RefTarget::resolved(update.after.clone()) {
                anyhow::bail!(stale_message(name.as_str(), &actual, &expected));
            }
        }
        // Delta bases may live in the reused pending packs, which
        // `request.packs` already lists, or in earlier packs of this push.
        for pack in packs {
            let pack_commits = pack.commits.iter().map(|id| id.hex()).collect_vec();
            let response = net(client.upload_pack(pack.bytes, &request.packs)).await?;
            // An empty ID means the server already had every object.
            if response.pack_id.is_empty() {
                continue;
            }
            pending.record(vec![response.pack_id.clone()], pack_commits)?;
            if !request.packs.contains(&response.pack_id) {
                request.packs.push(response.pack_id);
            }
        }
    }
    net(client.push(&request)).await
}

/// Reports why the server rejected a push.
fn report_rejection(
    ui: &Ui,
    id_len: usize,
    updates: &BookmarkUpdates,
    response: &pb::PushResponse,
) -> Result<(), CommandError> {
    for result in &response.results {
        if result.kind() != pb::RefKind::Bookmark {
            continue;
        }
        let Some((name, update)) = updates
            .iter()
            .find(|(name, _)| name.as_str() == result.name)
        else {
            continue;
        };
        match result.outcome() {
            Outcome::Stale => {
                let actual = convert::ref_target_from_pb(result.actual.as_ref(), id_len)
                    .map_err(user_err)?;
                let expected = RefTarget::resolved(update.before.clone());
                writeln!(
                    ui.warning_default(),
                    "{}",
                    stale_message(&result.name, &actual, &expected)
                )?;
            }
            Outcome::Invalid => {
                writeln!(
                    ui.warning_default(),
                    "The server rejected bookmark {}: {}",
                    name.as_symbol(),
                    result.message
                )?;
            }
            Outcome::Updated | Outcome::Unchanged | Outcome::NotAttempted => {}
        }
    }
    Ok(())
}
