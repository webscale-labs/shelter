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
//!
//! The machinery after the selection works on generic [`RefUpdate`]s
//! (bookmarks, tags or proposal refs `pr-N`): the conflict check and
//! `git.sign-on-push` ([`prepare_updates`]), the commit checks
//! ([`validate_heads`]), the `has` negotiation, the plan, pending packs, the
//! lease check against `/view` and the rejection report. `shl proposal`
//! uses it through [`push_refs`] (a CAS update of `pr-N`) and
//! [`upload_head`] (packs for a proposal created over REST). Bookmarks with
//! a name reserved for proposal refs (`pr-N`, `pr-N/...`) are never pushed.

use std::collections::HashMap;
use std::collections::HashSet;
use std::future;
use std::io;
use std::io::Write as _;
use std::iter;
use std::path::Path;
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
use jj_lib::repo::MutableRepo;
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
use shelter_proto::http::error_code;
use shelter_proto::pb;
use shelter_proto::pb::ref_update_result::Outcome;
use shelter_proto::refs::find_ref;
use shelter_proto::refs::is_reserved_bookmark_name;
use shelter_proto::rest::one_line;
use shelter_proto::walk::Planner;

/// How many bookmarks the description of a push names.
const MAX_NAMED: usize = 5;

use crate::RemoteArg;
use crate::client::Client;
use crate::client::is_lost_pack_error;
use crate::client::is_server_error;
use crate::client_id;
use crate::convert;
use crate::display::human_bytes;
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
    #[command(flatten)]
    remote: RemoteArg,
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

/// A compare-and-swap update of one server ref: `name` (of kind `kind`) moves
/// from `before` to `after` (`None` = absent). `before` is what this
/// repository last saw on the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefUpdate {
    pub kind: pb::RefKind,
    pub name: RefNameBuf,
    pub before: Option<CommitId>,
    pub after: Option<CommitId>,
}

impl RefUpdate {
    fn bookmark(name: RefNameBuf, update: Diff<Option<CommitId>>) -> Self {
        Self {
            kind: pb::RefKind::Bookmark,
            name,
            before: update.before,
            after: update.after,
        }
    }

    fn to_pb(&self) -> pb::RefUpdate {
        pb::RefUpdate {
            name: self.name.as_str().to_owned(),
            expected: convert::ref_target_to_pb(&RefTarget::resolved(self.before.clone())),
            new_target: convert::ref_target_to_pb(&RefTarget::resolved(self.after.clone())),
            force: false,
        }
    }

    /// `bookmark main`, `proposal pr-4`.
    fn describe(&self) -> String {
        format!("{} {}", self.kind.noun(), self.name.as_symbol())
    }
}

/// What the push safety checks allow, and whether to stop before sending.
#[derive(Clone, Copy, Debug, Default)]
pub struct PushOptions {
    pub allow_empty_description: bool,
    pub allow_private: bool,
    pub allow_conflicts: bool,
    pub dry_run: bool,
}

impl PushArgs {
    fn options(&self) -> PushOptions {
        PushOptions {
            allow_empty_description: self.allow_empty_description,
            allow_private: self.allow_private,
            allow_conflicts: self.allow_conflicts,
            dry_run: self.dry_run,
        }
    }
}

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
    let (remote_name, mut entry) = load_remote(&workspace_command, args.remote.name())?;
    let remote = RemoteName::new(&remote_name);
    let options = args.options();

    let mut tx = workspace_command.start_transaction();
    let (updates, tx_description) = select_updates(ui, &mut tx, remote, args, &options).await?;
    if updates.is_empty() {
        writeln!(ui.status(), "Nothing changed.")?;
        return Ok(());
    }
    push_refs(
        ui,
        tx,
        &remote_name,
        &mut entry,
        updates,
        tx_description,
        &options,
    )
    .await?;
    Ok(())
}

/// Checks that the commits `heads` would publish on `remote` have
/// descriptions and aren't private, unless `options` allow it.
pub async fn validate_heads(
    ui: &Ui,
    tx: &WorkspaceCommandTransaction<'_>,
    remote: &RemoteName,
    heads: &[CommitId],
    options: &PushOptions,
) -> Result<(), CommandError> {
    let workspace_helper = tx.base_workspace_helper();
    CommitsValidator::new(ui, workspace_helper, remote, options)?
        .validate_commits(heads)
        .await?
        .map_err(|reason| reason.to_command_error(workspace_helper))
}

/// Runs the checks every push runs after selecting its updates: warns about
/// (or refuses) conflicted commits, signs commits per `git.sign-on-push` (not
/// on a dry run) and prints the updates. Returns the updates pointing to the
/// re-signed commits. The commit checks are [`validate_heads`].
pub async fn prepare_updates(
    ui: &Ui,
    tx: &mut WorkspaceCommandTransaction<'_>,
    remote: &RemoteName,
    entry: &RemoteEntry,
    mut updates: Vec<RefUpdate>,
    options: &PushOptions,
) -> Result<Vec<RefUpdate>, CommandError> {
    check_conflicts(ui, tx, remote, entry, &updates, options.allow_conflicts).await?;
    if !options.dry_run && tx.settings().get_bool("git.sign-on-push")? {
        let to_push = ready_to_push_revset_expression(tx, remote, &updates);
        updates = sign_commits_before_push(ui, tx, to_push, updates).await?;
    }
    if let Some(mut formatter) = ui.status_formatter() {
        writeln!(formatter, "Changes to push to {}:", remote.as_symbol())?;
        print_commits_ready_to_push(formatter.as_mut(), tx.repo(), &updates).await?;
    }
    Ok(updates)
}

/// Pushes `updates` to the Shelter remote `remote_name` after
/// [`prepare_updates`]. Once the server accepted them, the remote-tracking
/// refs `name@remote` (tracked for bookmarks, untracked for proposals) and
/// their Git refs are updated in `tx`, which is then committed as
/// `description`. Returns the accepted updates, or `None` for a dry run.
pub async fn push_refs(
    ui: &Ui,
    mut tx: WorkspaceCommandTransaction<'_>,
    remote_name: &str,
    entry: &mut RemoteEntry,
    updates: Vec<RefUpdate>,
    description: String,
    options: &PushOptions,
) -> Result<Option<Vec<RefUpdate>>, CommandError> {
    let remote = RemoteName::new(remote_name);
    let repo_path = tx.base_workspace_helper().repo_path().to_owned();
    let updates = prepare_updates(ui, &mut tx, remote, entry, updates, options).await?;
    let new_heads = updates
        .iter()
        .filter_map(|update| update.after.clone())
        .collect_vec();
    let old_targets = updates
        .iter()
        .filter_map(|update| update.before.clone())
        .collect_vec();
    let delivery = Delivery::start(
        ui,
        tx.repo(),
        &repo_path,
        remote_name,
        entry,
        &new_heads,
        options.dry_run,
    )
    .await?;
    let Some(response) = delivery.push(&old_targets, &updates, &description).await? else {
        return Ok(None);
    };

    if response.accepted {
        let lock = remotes::lock_refs(&repo_path)?;
        record_remote_refs(tx.repo_mut(), remote, &updates);
        remotes::export_bookmarks(tx.repo_mut(), remote).map_err(|err| {
            err.hinted(format!(
                "The server accepted the push. Run `shl fetch --remote {remote_name}` to update \
                 the remote-tracking bookmarks."
            ))
        })?;
        tx.finish(ui, description).await?;
        drop(lock);
        writeln!(
            ui.status(),
            "Pushed to {} (server operation {}).",
            entry.url,
            response.op_seq
        )?;
        return Ok(Some(updates));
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
        format!(
            "Push rejected by the server: {}",
            one_line(&response.message)
        )
    };
    Err(user_error(message))
}

/// Uploads the packs the server needs to have `head` and its ancestors,
/// without updating any ref, e.g. to create an anonymous proposal over REST.
/// Returns the IDs of the packs to name (earlier uploads that are reused
/// included), or `None` for a dry run. The uploads stay in the pending file
/// until a push publishes them or the caller clears it
/// (`PendingPacks::clear`) after the server published them.
pub async fn upload_head(
    ui: &Ui,
    repo: &dyn Repo,
    repo_path: &Path,
    remote_name: &str,
    entry: &mut RemoteEntry,
    head: &CommitId,
    dry_run: bool,
) -> Result<Option<Vec<String>>, CommandError> {
    Delivery::start(
        ui,
        repo,
        repo_path,
        remote_name,
        entry,
        std::slice::from_ref(head),
        dry_run,
    )
    .await?
    .upload()
    .await
}

/// [`upload_head`] again after the server lost (or never had) the packs
/// `lost` that an earlier upload left pending: forgets them and uploads the
/// packs `head` needs anew. Returns the IDs of the packs to name.
pub async fn reupload_head(
    ui: &Ui,
    repo: &dyn Repo,
    repo_path: &Path,
    remote_name: &str,
    entry: &mut RemoteEntry,
    head: &CommitId,
    lost: &[String],
) -> Result<Vec<String>, CommandError> {
    PendingPacks::load(repo_path, remote_name)
        .and_then(|mut pending| pending.forget_packs(lost))
        .map_err(user_error)?;
    writeln!(ui.warning_default(), "{LOST_PACKS_WARNING}")?;
    Ok(Delivery::start(
        ui,
        repo,
        repo_path,
        remote_name,
        entry,
        std::slice::from_ref(head),
        false,
    )
    .await?
    .upload()
    .await?
    .unwrap_or_default())
}

const LOST_PACKS_WARNING: &str =
    "The server no longer has packs uploaded earlier; sending them again.";

/// Sets the remote-tracking refs of accepted `updates`: tracked for bookmarks
/// and tags, untracked for proposals. The caller holds `lock_refs` and
/// exports them as Git refs (`remotes::export_bookmarks`).
pub fn record_remote_refs(mut_repo: &mut MutableRepo, remote: &RemoteName, updates: &[RefUpdate]) {
    for update in updates {
        let target = RefTarget::resolved(update.after.clone());
        let symbol = update.name.to_remote_symbol(remote);
        let state = match update.kind {
            // Proposal refs never track a local bookmark.
            pb::RefKind::Proposal => RemoteRefState::New,
            pb::RefKind::Bookmark | pb::RefKind::Tag => RemoteRefState::Tracked,
        };
        let remote_ref = if target.is_absent() {
            RemoteRef::absent()
        } else {
            RemoteRef { target, state }
        };
        match update.kind {
            pb::RefKind::Bookmark | pb::RefKind::Proposal => {
                mut_repo.set_remote_bookmark(symbol, remote_ref);
            }
            pb::RefKind::Tag => mut_repo.set_remote_tag(symbol, remote_ref),
        }
    }
}

/// Sending the packs that make the server have some new heads, for a push or
/// a bare upload, with its retries: once with new limits after `too_large`,
/// and once without the reused pending packs if the server lost them.
struct Delivery<'a> {
    ui: &'a Ui,
    repo: &'a dyn Repo,
    repo_path: &'a Path,
    remote_name: &'a str,
    entry: &'a mut RemoteEntry,
    dry_run: bool,
    client: Client,
    objects: GitObjects,
    pending: PendingPacks,
    server_present: ServerPresent,
    retried_too_large: bool,
    retried_pending: bool,
}

impl<'a> Delivery<'a> {
    async fn start(
        ui: &'a Ui,
        repo: &'a dyn Repo,
        repo_path: &'a Path,
        remote_name: &'a str,
        entry: &'a mut RemoteEntry,
        new_heads: &[CommitId],
        dry_run: bool,
    ) -> Result<Self, CommandError> {
        let client = entry.client().map_err(user_error)?;
        let objects = GitObjects::new(repo.store()).map_err(user_error)?;
        let pending = PendingPacks::load(repo_path, remote_name).map_err(user_error)?;
        let remote = RemoteName::new(remote_name);
        let server_present = server_present_commits(repo, &client, remote, new_heads).await?;
        Ok(Self {
            ui,
            repo,
            repo_path,
            remote_name,
            entry,
            dry_run,
            client,
            objects,
            pending,
            server_present,
            retried_too_large: false,
            retried_pending: false,
        })
    }

    /// Plans and builds the packs to send (earlier versions in `old_targets`
    /// serve as delta hints); `None` on a dry run.
    async fn build(
        &self,
        old_targets: &[CommitId],
    ) -> Result<Option<(PushPlan, Vec<BuiltPack>)>, CommandError> {
        let plan = plan_push(
            self.repo,
            &self.objects,
            &self.pending,
            &self.server_present,
            old_targets,
        )
        .await?;
        if self.dry_run {
            writeln!(
                self.ui.status(),
                "Would send {} commits ({} objects).",
                plan.commits.len(),
                plan.items.len()
            )?;
            writeln!(self.ui.status(), "Dry-run requested, not pushing.")?;
            return Ok(None);
        }
        check_reproducible(&self.objects, self.repo.store(), &plan.commits)
            .await
            .map_err(user_error)?;
        let packs = build_packs(&self.objects, &plan.items, self.entry.max_pack_size)
            .await
            .map_err(user_error)?;
        Ok(Some((plan, packs)))
    }

    /// Prepares the next attempt after `err`, or fails with it.
    async fn retry(&mut self, err: anyhow::Error, plan: &PushPlan) -> Result<(), CommandError> {
        if is_server_error(&err, error_code::TOO_LARGE) && !self.retried_too_large {
            self.retried_too_large = true;
            let info = net(self.client.server_info()).await.map_err(user_error)?;
            self.entry.set_limits(&info);
            let mut remotes = RemotesFile::load(self.repo_path).map_err(user_error)?;
            if let Some(stored) = remotes.remotes.get_mut(self.remote_name) {
                stored.set_limits(&info);
                remotes.save(self.repo_path).map_err(user_error)?;
            }
            writeln!(
                self.ui.warning_default(),
                "The server's size limits changed; retrying with the new limits."
            )?;
            Ok(())
        } else if is_lost_pack_error(&err) && !plan.reused.is_empty() && !self.retried_pending {
            self.retried_pending = true;
            self.pending.remove(&plan.reused).map_err(user_error)?;
            writeln!(self.ui.warning_default(), "{LOST_PACKS_WARNING}")?;
            Ok(())
        } else {
            Err(push_error(err))
        }
    }

    /// Sends the push of `updates`, with the packs inline when they fit.
    /// Forgets the pending packs once the push is accepted. `None` on a dry
    /// run.
    async fn push(
        mut self,
        old_targets: &[CommitId],
        updates: &[RefUpdate],
        description: &str,
    ) -> Result<Option<pb::PushResponse>, CommandError> {
        loop {
            let Some((mut plan, packs)) = self.build(old_targets).await? else {
                return Ok(None);
            };
            let request = push_request(
                updates,
                description,
                std::mem::take(&mut plan.pending_packs),
            );
            let sent = send(
                self.ui,
                &self.client,
                self.entry,
                packs,
                request,
                updates,
                &mut self.pending,
            )
            .await;
            match sent {
                Ok(response) => {
                    if response.accepted {
                        self.pending.clear().map_err(user_error)?;
                    }
                    return Ok(Some(response));
                }
                Err(err) => self.retry(err, &plan).await?,
            }
        }
    }

    /// Uploads the packs without pushing. Returns the IDs of the packs that
    /// hold the commits, or `None` on a dry run.
    async fn upload(mut self) -> Result<Option<Vec<String>>, CommandError> {
        loop {
            let Some((mut plan, packs)) = self.build(&[]).await? else {
                return Ok(None);
            };
            let mut pack_ids = std::mem::take(&mut plan.pending_packs);
            print_sending(self.ui, &packs)?;
            match upload_packs(&self.client, packs, &mut pack_ids, &mut self.pending).await {
                Ok(()) => return Ok(Some(pack_ids)),
                Err(err) => self.retry(err, &plan).await?,
            }
        }
    }
}

/// The hint after a push the server refused because its commits are not
/// signed with a verified key.
const SIGNING_HINT: &str = "Sign your commits with an SSH key and register it with Shelter:\n  \
    jj config set --user signing.behavior own\n  \
    jj config set --user signing.backend ssh\n  \
    jj config set --user signing.key ~/.ssh/id_ed25519.pub\n  \
    jj config set --user git.sign-on-push true\n  \
    shl key add\n\
    Then re-sign the commits (e.g. `jj sign -r <revset>`) and push again.";

/// Converts a failed push into a user error, with hints for the server's
/// trunk rules.
fn push_error(err: anyhow::Error) -> CommandError {
    let hint = if is_server_error(&err, error_code::UNSIGNED_COMMITS) {
        Some(SIGNING_HINT)
    } else if is_server_error(&err, error_code::TRUNK_PUSH_FORBIDDEN) {
        Some("Propose the change with `shl proposal` instead.")
    } else {
        None
    };
    let error = user_error(err);
    match hint {
        Some(hint) => error.hinted(hint),
        None => error,
    }
}

fn push_request(updates: &[RefUpdate], description: &str, packs: Vec<String>) -> pb::PushRequest {
    let refs = |kind: pb::RefKind| {
        updates
            .iter()
            .filter(|update| update.kind == kind)
            .map(RefUpdate::to_pb)
            .collect()
    };
    pb::PushRequest {
        packs,
        bookmarks: refs(pb::RefKind::Bookmark),
        tags: refs(pb::RefKind::Tag),
        description: description.to_owned(),
        client: client_id(),
        pack: Bytes::new(),
        capabilities: vec![],
        proposals: refs(pb::RefKind::Proposal),
    }
}

/// Selects bookmark updates like `jj git push`. Bookmarks created by
/// `--change`/`--named` are added to `tx`. Names reserved for proposal refs
/// (`pr-N`) are never pushed as bookmarks.
async fn select_updates(
    ui: &Ui,
    tx: &mut WorkspaceCommandTransaction<'_>,
    remote: &RemoteName,
    args: &PushArgs,
    options: &PushOptions,
) -> Result<(Vec<RefUpdate>, String), CommandError> {
    let mut updates: Vec<RefUpdate> = vec![];
    if args.all || args.tracked || args.deleted {
        let view = tx.repo().view();
        let mut validator = CommitsValidator::new(ui, tx.base_workspace_helper(), remote, options)?;
        for (name, targets) in view.local_remote_bookmarks(remote) {
            if skip_proposal_name(ui, name, &targets)? {
                continue;
            }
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
                    Ok(()) => updates.push(RefUpdate::bookmark(name.to_owned(), update)),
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
        let description = format!("push {what} to shelter remote {}", remote.as_symbol());
        return Ok((updates, description));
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
        ensure_not_proposal_name(name)?;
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
        ensure_not_proposal_name(name)?;
        let view = tx.repo().view();
        let remote_symbol = name.to_remote_symbol(remote);
        let targets = LocalAndRemoteRef {
            local_target: view.get_local_bookmark(name),
            remote_ref: view.get_remote_bookmark(remote_symbol),
        };
        let classified = classify_bookmark_update(remote_symbol, targets, true, false);
        add_named_update(ui, &mut updates, name, remote_symbol, classified)?;
    }

    let view = tx.repo().view();
    for (name, targets) in find_bookmarks_to_push(ui, view, &args.bookmark, remote)? {
        if !seen.insert(name.to_owned()) {
            continue;
        }
        ensure_not_proposal_name(name)?;
        let remote_symbol = name.to_remote_symbol(remote);
        // The user named the bookmark, so their intent is clear: allow
        // creating and deleting it.
        let allow_new = !has_tracked_remote_bookmarks(tx.repo(), name);
        let classified = classify_bookmark_update(remote_symbol, targets, allow_new, true);
        add_named_update(ui, &mut updates, name, remote_symbol, classified)?;
    }

    // The commits of the bookmarks named above must pass the checks; the
    // bookmarks the revisions select below are skipped with a warning instead.
    let new_heads = updates
        .iter()
        .filter_map(|update| update.after.clone())
        .collect_vec();
    validate_heads(ui, tx, remote, &new_heads, options).await?;
    let mut validator = CommitsValidator::new(ui, tx.base_workspace_helper(), remote, options)?;
    validator.known_heads.extend(new_heads);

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
            || skip_proposal_name(ui, name, &targets)?
        {
            continue;
        }
        seen.insert(name.to_owned());
        let remote_symbol = name.to_remote_symbol(remote);
        match classify_bookmark_update(remote_symbol, targets, false, false) {
            Ok(Some(update)) => match validator.validate_update(&update).await? {
                Ok(()) => updates.push(RefUpdate::bookmark(name.to_owned(), update)),
                Err(reason) => reason.print(ui, tx.base_workspace_helper(), name)?,
            },
            Ok(None) => {}
            Err(reason) => reason.print(ui)?,
        }
    }

    let description = match updates.as_slice() {
        [update] => format!(
            "push bookmark {} to shelter remote {}",
            update.name.as_symbol(),
            remote.as_symbol()
        ),
        _ => {
            let names = (updates.iter().take(MAX_NAMED))
                .map(|update| update.name.as_symbol())
                .join(", ");
            let more = match updates.len().saturating_sub(MAX_NAMED) {
                0 => String::new(),
                more => format!(" and {more} more"),
            };
            format!(
                "push bookmarks {names}{more} to shelter remote {}",
                remote.as_symbol()
            )
        }
    };
    Ok((updates, description))
}

/// Adds the update of a bookmark the user named (or created), which must be
/// pushable; one that already matches the remote is reported and skipped.
fn add_named_update(
    ui: &Ui,
    updates: &mut Vec<RefUpdate>,
    name: &RefName,
    remote_symbol: RemoteRefSymbol<'_>,
    classified: Result<Option<Diff<Option<CommitId>>>, RejectedRefUpdateReason>,
) -> Result<(), CommandError> {
    match classified {
        Ok(Some(update)) => updates.push(RefUpdate::bookmark(name.to_owned(), update)),
        Ok(None) => writeln!(
            ui.status(),
            "Bookmark {remote_symbol} already matches {}",
            name.as_symbol()
        )?,
        Err(reason) => return Err(reason.into()),
    }
    Ok(())
}

/// Whether a bulk selection skips bookmark `name` because the name is
/// reserved for proposal refs (`pr-N` or `pr-N/...`). The remote-tracking
/// proposal refs `pr-N@remote` that `shl fetch` imports are skipped
/// silently; a local bookmark of such a name (e.g. after
/// `jj bookmark track pr-N@remote`) gets a warning.
fn skip_proposal_name(ui: &Ui, name: &RefName, targets: &LocalAndRemoteRef) -> io::Result<bool> {
    if !is_reserved_bookmark_name(name.as_str()) {
        return Ok(false);
    }
    if targets.local_target.is_present() {
        writeln!(
            ui.warning_default(),
            "Won't push bookmark {}: the name is reserved for proposal refs",
            name.as_symbol()
        )?;
    }
    Ok(true)
}

/// Refuses to push a bookmark whose name is reserved for proposal refs.
fn ensure_not_proposal_name(name: &RefName) -> Result<(), CommandError> {
    if is_reserved_bookmark_name(name.as_str()) {
        return Err(user_error(format!(
            "Won't push bookmark {}: the name is reserved for proposal refs",
            name.as_symbol()
        ))
        .hinted("Proposals are updated with `shl proposal`; rename the bookmark to push it."));
    }
    Ok(())
}

/// The update `shl push -b NAME` would push for the existing local bookmark
/// `name` to `remote`, with the same refusals: a reserved name, a conflicted
/// local or remote bookmark, an untracked remote bookmark, or a new remote
/// bookmark when `name` already tracks another remote. `None` if the remote
/// bookmark already matches.
pub fn named_bookmark_update(
    repo: &dyn Repo,
    remote: &RemoteName,
    name: &RefName,
) -> Result<Option<Diff<Option<CommitId>>>, CommandError> {
    ensure_not_proposal_name(name)?;
    let view = repo.view();
    let remote_symbol = name.to_remote_symbol(remote);
    let targets = LocalAndRemoteRef {
        local_target: view.get_local_bookmark(name),
        remote_ref: view.get_remote_bookmark(remote_symbol),
    };
    let allow_new = !has_tracked_remote_bookmarks(repo, name);
    Ok(classify_bookmark_update(
        remote_symbol,
        targets,
        allow_new,
        false,
    )?)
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
        options: &PushOptions,
    ) -> Result<Self, CommandError> {
        let repo = workspace_helper.repo().as_ref();
        let known_heads = remote_bookmark_heads(repo.view(), remote);
        let immutable_heads = resolve_immutable_heads(workspace_helper)?;
        let private_commits = if options.allow_private {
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
            allow_empty_description: options.allow_empty_description,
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
    updates: &[RefUpdate],
    allow_conflicts: bool,
) -> Result<(), CommandError> {
    let workspace_helper = tx.base_workspace_helper();
    let repo = tx.repo();
    let base = RevsetExpression::commits(remote_bookmark_heads(repo.view(), remote))
        .union(&resolve_immutable_heads(workspace_helper)?);
    let mut warned = HashSet::new();
    for update in updates {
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
            if update.kind == pb::RefKind::Bookmark
                && update.name.as_str() == entry.default_bookmark
                && !allow_conflicts
            {
                let mut error = user_error(format!(
                    "Won't push conflicted commit {} to {}, the remote's default bookmark",
                    short_commit_hash(commit.id()),
                    update.name.as_symbol()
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
                    "Pushing conflicted commit {} ({})",
                    short_commit_hash(commit.id()),
                    update.describe()
                )?;
            }
        }
    }
    Ok(())
}

fn ready_to_push_revset_expression(
    tx: &WorkspaceCommandTransaction,
    remote: &RemoteName,
    updates: &[RefUpdate],
) -> Arc<UserRevsetExpression> {
    let workspace_helper = tx.base_workspace_helper();
    let repo = workspace_helper.repo();
    let new_heads = updates
        .iter()
        .filter_map(|update| update.after.clone())
        .collect_vec();
    RevsetExpression::commits(remote_bookmark_heads(repo.view(), remote))
        .union(workspace_helper.env().immutable_heads_expression())
        .range(&RevsetExpression::commits(new_heads))
}

/// The targets of `remote`'s remote-tracking bookmarks: commits the server
/// is known to have.
fn remote_bookmark_heads(view: &View, remote: &RemoteName) -> Vec<CommitId> {
    view.remote_bookmarks(remote)
        .flat_map(|(_, remote_ref)| remote_ref.target.added_ids())
        .cloned()
        .collect()
}

fn resolve_immutable_heads(
    workspace_helper: &WorkspaceCommandHelper,
) -> Result<Arc<ResolvedRevsetExpression>, CommandError> {
    Ok(workspace_helper
        .attach_revset_evaluator(workspace_helper.env().immutable_heads_expression().clone())
        .resolve()?)
}

/// Signs the user's unsigned commits about to be pushed
/// (`git.sign-on-push`), like `jj git push`. Returns the updates pointing to
/// the rewritten commits.
async fn sign_commits_before_push(
    ui: &Ui,
    tx: &mut WorkspaceCommandTransaction<'_>,
    commits_to_push: Arc<UserRevsetExpression>,
    updates: Vec<RefUpdate>,
) -> Result<Vec<RefUpdate>, CommandError> {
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
        .map(|update| RefUpdate {
            after: update
                .after
                .map(|id| old_to_new.get(&id).cloned().unwrap_or(id)),
            ..update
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
    updates: &[RefUpdate],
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
    for update in updates {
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
            "  {}: {} [{description}]",
            update.kind.noun(),
            update.name.as_symbol()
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
    let commit_ids: HashSet<CommitId> = workspace_command
        .attach_revset_evaluator(expression)
        .evaluate_to_commit_ids()?
        .try_collect()
        .await?;
    if commit_ids.is_empty() {
        writeln!(
            ui.warning_default(),
            "No bookmarks found in the default push revset: remote_bookmarks(remote={})..@",
            remote.as_symbol()
        )?;
    }
    Ok(commit_ids)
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
        let commit_ids: Vec<CommitId> = expression.evaluate_to_commit_ids()?.try_collect().await?;
        if commit_ids.is_empty() {
            writeln!(
                ui.warning_default(),
                "No bookmarks point to the specified revisions: {rev_arg}"
            )?;
        }
        revision_commit_ids.extend(commit_ids);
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
/// commits that might have to be sent for `new_heads` it already has.
async fn server_present_commits(
    repo: &dyn Repo,
    client: &Client,
    remote: &RemoteName,
    new_heads: &[CommitId],
) -> Result<ServerPresent, CommandError> {
    let new_heads = new_heads.to_vec();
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
    let has = net(client.has(&ids)).await.map_err(user_error)?;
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

/// Plans the commits to send. `old_targets` are the targets the pushed refs
/// replace, whose earlier versions of the pushed changes serve as delta
/// hints.
async fn plan_push(
    repo: &dyn Repo,
    objects: &GitObjects,
    pending: &PendingPacks,
    server: &ServerPresent,
    old_targets: &[CommitId],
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
    for (index, upload) in pending.uploads().iter().enumerate() {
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
    let old_targets: Vec<CommitId> = old_targets
        .iter()
        .filter(|id| server.known.contains(id))
        .cloned()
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
    )
    .with_push_limits();
    for (id, change_id) in &missing {
        let hints = predecessors
            .get(change_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        planner
            .add_commit_with_hints(&convert::id_bytes(id), hints)
            .await
            .map_err(|err| {
                user_error_with_message(format!("Won't push commit {}", short_commit_hash(id)), err)
            })?;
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

fn stale_message(update: &RefUpdate, actual: &RefTarget) -> String {
    format!(
        "{} moved on the server (to {}) since it was last fetched (at {}); run `shl fetch` \
         first",
        update.describe(),
        describe_target(actual),
        describe_target(&RefTarget::resolved(update.before.clone()))
    )
}

fn print_sending(ui: &Ui, packs: &[BuiltPack]) -> io::Result<()> {
    if packs.is_empty() {
        return Ok(());
    }
    let total: u64 = packs.iter().map(|pack| pack.bytes.len() as u64).sum();
    let raw_size: u64 = packs.iter().map(|pack| pack.raw_size).sum();
    let commits: usize = packs.iter().map(|pack| pack.commits.len()).sum();
    let objects: usize = packs.iter().map(|pack| pack.objects).sum();
    writeln!(
        ui.status(),
        "Sending {commits} commits, {objects} objects ({} for {} of content).",
        human_bytes(total),
        human_bytes(raw_size)
    )
}

/// Sends the push with the packs inline when they fit, else uploads them
/// first (after checking the leases).
async fn send(
    ui: &Ui,
    client: &Client,
    entry: &RemoteEntry,
    mut packs: Vec<BuiltPack>,
    mut request: pb::PushRequest,
    updates: &[RefUpdate],
    pending: &mut PendingPacks,
) -> anyhow::Result<pb::PushResponse> {
    print_sending(ui, &packs)?;
    let inline = matches!(
        packs.as_slice(),
        [pack] if pack.bytes.len() as u64 <= entry.max_inline_pack_size
    );
    if inline && let Some(pack) = packs.pop() {
        request.pack = Bytes::from(pack.bytes);
        return net(client.push(&request)).await;
    }
    if !packs.is_empty() {
        // Check the leases before uploading a lot of data.
        let view = net(client.view()).await?;
        let id_len = entry.object_format.object_id_length as usize;
        for update in updates {
            let refs = match update.kind {
                pb::RefKind::Bookmark => &view.bookmarks,
                pb::RefKind::Tag => &view.tags,
                pb::RefKind::Proposal => &view.proposals,
            };
            let actual = find_ref(refs, update.name.as_str()).and_then(|r| r.target.as_ref());
            let actual = convert::ref_target_from_pb(actual, id_len)?;
            if actual != RefTarget::resolved(update.before.clone())
                && actual != RefTarget::resolved(update.after.clone())
            {
                anyhow::bail!(stale_message(update, &actual));
            }
        }
        upload_packs(client, packs, &mut request.packs, pending).await?;
    }
    net(client.push(&request)).await
}

/// Uploads `packs` one by one, recording each in the pending file. Delta
/// bases may live in the reused pending packs, which `pack_ids` already
/// lists, or in earlier packs of this upload, whose IDs join `pack_ids`.
async fn upload_packs(
    client: &Client,
    packs: Vec<BuiltPack>,
    pack_ids: &mut Vec<String>,
    pending: &mut PendingPacks,
) -> anyhow::Result<()> {
    for pack in packs {
        let pack_commits = pack.commits.iter().map(|id| id.hex()).collect_vec();
        let response = net(client.upload_pack(pack.bytes, pack_ids)).await?;
        // An empty ID means the server already had every object.
        if response.pack_id.is_empty() {
            continue;
        }
        pending.record(vec![response.pack_id.clone()], pack_commits)?;
        if !pack_ids.contains(&response.pack_id) {
            pack_ids.push(response.pack_id);
        }
    }
    Ok(())
}

fn report_rejection(
    ui: &Ui,
    id_len: usize,
    updates: &[RefUpdate],
    response: &pb::PushResponse,
) -> Result<(), CommandError> {
    for result in &response.results {
        let Some(update) = updates
            .iter()
            .find(|update| update.kind == result.kind() && update.name.as_str() == result.name)
        else {
            continue;
        };
        match result.outcome() {
            Outcome::Stale => {
                let actual = convert::ref_target_from_pb(result.actual.as_ref(), id_len)
                    .map_err(user_error)?;
                writeln!(ui.warning_default(), "{}", stale_message(update, &actual))?;
            }
            Outcome::Invalid => {
                writeln!(
                    ui.warning_default(),
                    "The server rejected {}: {}",
                    update.describe(),
                    one_line(&result.message)
                )?;
            }
            Outcome::Updated | Outcome::Unchanged | Outcome::NotAttempted => {}
        }
    }
    Ok(())
}
