//! On-demand and scheduled updates of the inputs in `flake.lock` and `.tack/pins.lock.json`.
//!
//! A run finds the newest commits of GitHub inputs ([`github`](super::github)) and of projects on
//! this server ([`shelter_commit`](super::shelter_commit)), computes their NAR hashes without running
//! any code of theirs ([`source_tree`](super::source_tree)), rewrites the lock file
//! ([`inputs`](super::inputs)), and opens or updates one server-signed proposal to trunk
//! ([`file_edit::save`]).
//!
//! What a run needs of a proposal later is in [`auto_merge`](super::auto_merge).

use std::collections::HashSet;
use std::sync::LazyLock;

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use parking_lot::Mutex;
use sha2::{Digest as _, Sha256};

use super::auto_merge::{edited_by_others, on_proposal_checks_finished, record_proposal};
use super::github::UpstreamResolver;
use super::inputs::{TACK_LOCK, UpdatedLock, Updater, update_flake_lock, update_tack_lock};
use super::schedule::{
    LockUpdateRunResult, LockUpdateTarget, UpdatedInputSummary, read_schedule, record_outcome,
};
use crate::AppState;
use crate::server::entities::project;
use crate::server::enums::ProposalState;
use crate::server::error::{ApiError, ApiResult};
use crate::server::flake_lock;
use crate::server::projects;
use crate::server::proposals::file_edit::{self, FileEdit, SaveTo};
use crate::server::proposals::rows as proposal_rows;
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::typeid::{ProjectId, UserId};

/// Most runs at once.
static RUNS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// The projects of the runs that go on or wait. One project gets one of [`RUNS`] at most.
static RUNNING: LazyLock<Mutex<HashSet<ProjectId>>> = LazyLock::new(Mutex::default);

/// The inputs that a message names.
const MAX_NAMED: usize = 5;

/// The error code of a run while another one of the project goes on.
pub(super) const RUNS_ALREADY: &str = "update_running";

/// The place of a project in [`RUNNING`].
pub(super) struct Running(ProjectId);

impl Running {
    pub(super) fn start(project: &ProjectId) -> ApiResult<Self> {
        if !RUNNING.lock().insert(project.clone()) {
            return Err(ApiError::conflict(
                RUNS_ALREADY,
                "An update of the lockfile is running already.",
            ));
        }
        Ok(Self(project.clone()))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.lock().remove(&self.0);
    }
}

/// Updates `flake.lock` as `actor`, from this server alone.
#[cfg(test)]
pub(crate) async fn update_now(
    state: &AppState,
    actor: &UserId,
    path: &str,
) -> ApiResult<LockUpdateRunResult> {
    let project = projects::find_by_path(&state.db, path).await?.unwrap();
    let github = super::github::GitHub::new(&state.data_dir);
    execute_lock_update(state, actor, &project, LockUpdateTarget::Flake, "", &github).await
}

/// Updates the inputs in the lock file of `project` that `filter` names, all of them if it is empty,
/// and proposes the result as `actor`.
pub(super) async fn execute_lock_update(
    state: &AppState,
    actor: &UserId,
    project: &project::Model,
    target: LockUpdateTarget,
    filter: &str,
    resolver: &dyn UpstreamResolver,
) -> ApiResult<LockUpdateRunResult> {
    let rules = projects::merge_rules(&state.db, project).await?;
    if !rules.web_commits() {
        return Err(ApiError::conflict(
            "signature_required",
            format!(
                "{} requires personal SSH signatures on every change, so Shelter cannot open \
                 server-signed lockfile update proposals.",
                project.path
            ),
        ));
    }
    let _running = Running::start(&project.id)?;
    let _permit = RUNS.acquire().await.map_err(ApiError::internal)?;
    let path = projects::storage_path(project).map_err(ApiError::internal)?;
    let snapshot = state.registry.snapshot(&path).await?;
    let trunk = snapshot.resolve("trunk()").await?;
    let updater = Updater {
        state,
        actor,
        consumer: &project.id,
        resolver,
    };
    let UpdatedLock {
        file,
        text,
        updated,
        skipped,
        failed,
    } = update_lock(&updater, &snapshot, &trunk, target, filter).await?;

    let now = now_millis();
    let mut unchanged_head = None;
    let mut reused = false;
    let (status, message, number) = if updated.is_empty() {
        let message = if !failed.is_empty() {
            format!("No input in {file} was updated.")
        } else if skipped.is_empty() {
            format!("All eligible inputs in {file} are already up to date.")
        } else {
            format!("No updates available in {file}.")
        };
        ("up_to_date", message, None)
    } else {
        let hash = hex::encode(&Sha256::digest(text.as_bytes())[..8]);
        let edit = FileEdit {
            file: RepoPathBuf::from_internal_string(file).map_err(ApiError::internal)?,
            message: commit_message(file, &updated, &skipped, &failed),
            key: format!("lock-update:{file}:{}:{hash}", trunk.hex()),
            base: trunk,
            contents: text,
            more: Vec::new(),
            updater: true,
        };
        let count = updated.len();
        let inputs = if count == 1 { "input" } else { "inputs" };
        match propose(&updater, &snapshot, &path, project, edit).await? {
            Proposed::New(number) => {
                let message =
                    format!("Opened proposal #{number} updating {count} {inputs} in {file}.");
                ("updated", message, Some(number))
            }
            Proposed::Updated(number) => {
                reused = true;
                let message =
                    format!("Updated proposal #{number} updating {count} {inputs} in {file}.");
                ("updated", message, Some(number))
            }
            Proposed::Unchanged(number, head) => {
                reused = true;
                unchanged_head = Some(head);
                let message =
                    format!("Open proposal #{number} already contains the latest {file} updates.");
                ("up_to_date", message, Some(number))
            }
        }
    };
    let status = if failed.is_empty() { status } else { "error" };
    let message = with_reasons(message, &skipped, &failed);
    record_outcome(&state.db, &project.id, now, status, &message, number).await;
    // A restart or an error may have kept it from merging when its checks ended.
    if let Some(head) = unchanged_head {
        let head = head.hex();
        Box::pin(on_proposal_checks_finished(state, &project.id, None, &head)).await;
    }
    Ok(LockUpdateRunResult {
        lock_file: file.to_owned(),
        updated,
        skipped,
        failed,
        proposal_number: number,
        reused_proposal: reused,
        message,
    })
}

/// Updates the lock file of `trunk` that `target` means.
async fn update_lock(
    updater: &Updater<'_>,
    snapshot: &Snapshot,
    trunk: &CommitId,
    target: LockUpdateTarget,
    filter: &str,
) -> ApiResult<UpdatedLock> {
    let read = async |name: &str| flake_lock::read_file(snapshot, trunk, name).await;
    let missing = |message: &str| ApiError::bad_request("missing_lockfile", message);
    let updated = if target != LockUpdateTarget::Flake
        && let Some(lock) = read(TACK_LOCK).await?
    {
        let toml = read(".tack/pins.toml").await?.ok_or_else(|| {
            missing("This repository has no .tack/pins.toml on trunk, which says what to update.")
        })?;
        update_tack_lock(updater, &lock, &toml, filter).await
    } else if target != LockUpdateTarget::Tack
        && let Some(lock) = read("flake.lock").await?
    {
        let nix = read("flake.nix").await?;
        update_flake_lock(updater, nix.as_deref(), &lock, filter).await
    } else {
        return Err(missing(match target {
            LockUpdateTarget::Tack => "This repository has no .tack/pins.lock.json on trunk.",
            LockUpdateTarget::Flake => "This repository has no flake.lock on trunk.",
            LockUpdateTarget::Auto => {
                "This repository has neither .tack/pins.lock.json nor flake.lock on trunk."
            }
        }));
    };
    updated.map_err(|err| ApiError::bad_request("lock_update_failed", format!("{err:#}")))
}

/// The number of the proposal that has an update.
enum Proposed {
    New(i32),
    Updated(i32),
    /// It had the same update before, at this head.
    Unchanged(i32, CommitId),
}

/// Puts `edit` on top of the open proposal of an earlier run, or into a new one.
async fn propose(
    updater: &Updater<'_>,
    snapshot: &Snapshot,
    path: &ProjectPath,
    project: &project::Model,
    edit: FileEdit,
) -> ApiResult<Proposed> {
    let &Updater { state, actor, .. } = updater;
    let to = &project.default_bookmark;
    let last = read_schedule(&state.db, &project.id).await?.proposal_number;
    if let Some((number, head)) = open_proposal(state, project, last).await? {
        // On top of the head, the update would undo what someone else did, unless they did the same.
        let file = edit.file.as_internal_file_string();
        let current = flake_lock::read_text(snapshot, &head, file).await;
        let same = matches!(current, Ok(Some(text)) if text == edit.contents);
        if !same && edited_by_others(state, snapshot, &project.id, &head, &edit.file).await? {
            return Err(ApiError::conflict(
                "edited_by_others",
                format!(
                    "Someone else changed {file} in proposal #{number}, so it is not updated. Merge \
                     or close it to get new updates."
                ),
            ));
        }
        let on_top = FileEdit {
            base: head.clone(),
            ..edit.clone()
        };
        let to = SaveTo::Proposal {
            number,
            to: to.clone(),
        };
        match file_edit::save(state, actor, path, on_top, to).await {
            Ok(saved) => {
                let number = record_proposal(&state.db, &project.id, &saved).await?;
                return Ok(Proposed::Updated(number));
            }
            Err(err) if err.code == "no_changes" => return Ok(Proposed::Unchanged(number, head)),
            Err(err) if err.status.is_server_error() => return Err(err),
            // It diverged, or can't take the edit cleanly.
            Err(_) => {}
        }
    }
    let to = SaveTo::NewProposal(to.clone());
    let saved = file_edit::save(state, actor, path, edit, to).await?;
    let number = record_proposal(&state.db, &project.id, &saved).await?;
    Ok(Proposed::New(number))
}

/// The proposal `number` with its head, if it is open and still one to the default bookmark.
pub(super) async fn open_proposal(
    state: &AppState,
    project: &project::Model,
    number: Option<i32>,
) -> ApiResult<Option<(i32, CommitId)>> {
    let Some(number) = number else {
        return Ok(None);
    };
    let row = proposal_rows::by_number(&state.db, &project.id, number).await?;
    let open = row.map(|row| row.proposal).filter(|proposal| {
        proposal.state == ProposalState::Open && proposal.to_bookmark == project.default_bookmark
    });
    let Some(proposal) = open else {
        return Ok(None);
    };
    let latest = proposal_rows::latest_revision(&state.db, &proposal.id).await?;
    let head = latest.map(|latest| proposal_rows::commit_id(&latest.head_commit_id));
    Ok(head.transpose()?.map(|head| (number, head)))
}

fn commit_message(
    file: &str,
    updated: &[UpdatedInputSummary],
    skipped: &[String],
    failed: &[String],
) -> String {
    let title = match updated {
        [one] => one.name.clone(),
        several => format!("{} inputs", several.len()),
    };
    let mut message = format!(
        "chore(nix): update {title} in {file}\n\n\
         Automated lockfile update generated by Shelter.\n\n\
         | Input | Source | From | To |\n\
         | --- | --- | --- | --- |\n"
    );
    let short = |rev: &str| rev.get(..10).unwrap_or(rev).to_owned();
    for input in updated {
        message.push_str(&format!(
            "| `{}` | `{}` | `{}` | `{}` |\n",
            input.name,
            input.source,
            short(&input.old_rev),
            short(&input.new_rev)
        ));
    }
    for (what, inputs) in [("Skipped", skipped), ("Could not check", failed)] {
        if !inputs.is_empty() {
            message.push_str(&format!("\n{what}: {}.\n", name_some(inputs)));
        }
    }
    message
}

/// Adds the inputs that a run left out to what it did.
fn with_reasons(mut message: String, skipped: &[String], failed: &[String]) -> String {
    for (what, inputs) in [("Could not check", failed), ("Skipped", skipped)] {
        if !inputs.is_empty() {
            message.push_str(&format!(" {what}: {}.", name_some(inputs)));
        }
    }
    message
}

fn name_some(inputs: &[String]) -> String {
    let named = inputs.iter().take(MAX_NAMED);
    let mut named: Vec<String> = named.map(|input| truncated(input, 200)).collect();
    if inputs.len() > MAX_NAMED {
        named.push(format!("{} more", inputs.len() - MAX_NAMED));
    }
    named.join(", ")
}

/// `text` in at most `max` bytes.
pub(super) fn truncated(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    format!("{}...", &text[..text.floor_char_boundary(max - 3)])
}
