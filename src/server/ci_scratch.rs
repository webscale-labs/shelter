//! Ephemeral scratch CI and dry-run effect runs without throwaway commits
//! (`agent-docs/nix-forge-plan.md` §7).
//!
//! A scratch run checks one commit for one user. The commit needs no bookmark: the server keeps it
//! under a hidden ref ([`HiddenRef`]) for as long as the run, so no view, clone or revset shows it,
//! and only the run's owner and the maintainers of the project can fetch it by its ID
//! ([`fetchable`]). A run lives for 7 days. Then its row, its job with the log, and its hidden ref
//! go together, and the packs that nothing else needs are released.
//!
//! The newest run of a change is its *current* one, and only those count against the limits. The
//! runs that it replaced stay as history while there is room, the newest [`MAX_HISTORY`] of a
//! change at most.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use jj_lib::backend::{CommitId, TreeValue};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::{
    ConnectionTrait as _, DatabaseConnection, DbErr, FromQueryResult, TransactionTrait as _,
};
use serde::{Deserialize, Serialize};
use shelter_proto::ObjectKind;
use treat::IntoError as _;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci::{
    self, CacheAccess, CheckRun, CheckStatus, LiveRunState, RunUpdates, Runner, guest,
};
use crate::server::ci_automation::{self, Job, Outcome};
use crate::server::ci_effects::{self, RecordedSinkRequest};
use crate::server::ci_graph::BuildGraph;
use crate::server::ci_runners;
use crate::server::ci_shelter_pins::{OutputAudience, require_ci_output};
use crate::server::entities::{project, user};
use crate::server::error::{ApiError, ApiResult};
use crate::server::fetch::unknown_commit as unknown_wanted;
use crate::server::project::{Overlay, Project};
use crate::server::projects::can_maintain;
use crate::server::proposals::rows;
use crate::server::proposals::service::{
    self as proposal_service, AnonymousSource, CreateProposal, ProposalSource,
};
use crate::server::push;
use crate::server::query::statement;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::files::{self, EntryKind, PathRead};
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::server_commit::{self, NewCommit};
use crate::server::storage::{
    HiddenRef, MAX_PUBLISH_ATTEMPTS, ProjectId as StorageProjectId, ProjectPath, now_millis,
};
use crate::server::subprojects::is_wiki;
use crate::server::typeid::{ProjectId, UserId};

/// Scratch runs expire automatically after 7 days.
pub const SCRATCH_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Most changes of a user in a project that have a scratch run.
pub const MAX_SCRATCH_RUNS_PER_USER_PROJECT: i64 = 20;
/// Most bytes in the packs of a user's scratch runs in a project, with the memory that their indexes
/// take when they are read (64 MiB).
pub const MAX_SCRATCH_BYTES_PER_USER_PROJECT: i64 = 64 << 20;
/// Most runs of one change that are kept, the current one included.
const MAX_HISTORY: usize = 12;
/// How often a running check looks whether its run was deleted.
const DELETED_POLL: Duration = Duration::from_secs(2);

/// Request payload to start a scratch run on an uploaded commit.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct CreateScratchRunRequest {
    pub commit_id: String,
    pub change_id: String,
    /// Also run the effects of the commit as a dry run, once its checks passed.
    #[serde(default)]
    pub run_effects: bool,
    /// The only effect to run. `None` runs every push effect.
    #[serde(default)]
    pub effect: Option<String>,
    /// The uploaded packs that hold the commit and its new objects; empty for a commit that the
    /// server already has.
    #[serde(default)]
    pub packs: Vec<String>,
}

/// Request payload to run a scratch run again with some files changed.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct RerunScratchRequest {
    /// The new contents of files. Without any, the same commit runs again.
    pub edits: Vec<ScratchFileEdit>,
    /// `None` keeps what the run had.
    pub run_effects: Option<bool>,
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct ScratchFileEdit {
    pub file_path: String,
    pub content: String,
}

/// View of a scratch run returned to browsers, REST clients, and `shl ci run`.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScratchRunView {
    pub id: i64,
    pub job_id: Option<i64>,
    pub project_path: String,
    pub change_id: String,
    pub commit_id: String,
    pub ref_name: String,
    pub run_effects: bool,
    /// The only effect that a dry run runs; `None` for all of them.
    pub effect: Option<String>,
    pub target_system: Option<String>,
    pub status: String,
    /// The output so far. `None` in lists, and before there is any.
    pub log: Option<String>,
    /// What the dry run of the effects would have sent. `None` in lists, if no dry run came to an
    /// end, and for who may not see the output.
    pub recorded_requests: Option<Vec<RecordedSinkRequest>>,
    pub url: String,
    pub jj_bring_back_command: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// Full workbench payload for `/[owner]/[project]/scratch/[id]`.
#[treat::schema]
#[derive(Clone, Debug, PartialEq)]
pub struct ScratchRunWorkbench {
    pub run: ScratchRunView,
    /// The build steps so far.
    pub graph: Option<BuildGraph>,
    pub is_owner: bool,
    /// Editable file paths of the scratch commit, `flake.nix` and other Nix files first.
    pub files: Vec<String>,
    /// The runs of the same change that are kept, newest first.
    pub history: Vec<ScratchRunView>,
}

/// `AUTOINCREMENT`, so that who follows a run that is deleted never sees a later one instead.
const RUNS_DDL: &str = "CREATE TABLE IF NOT EXISTS shelter_scratch_runs (
     id INTEGER PRIMARY KEY AUTOINCREMENT,
     project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
     user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
     change_id TEXT NOT NULL,
     commit_id TEXT NOT NULL,
     ref_name TEXT NOT NULL,
     run_effects INTEGER NOT NULL DEFAULT 0,
     job_id INTEGER,
     recorded_requests_json TEXT,
     pack_bytes INTEGER NOT NULL DEFAULT 0,
     created_at INTEGER NOT NULL,
     expires_at INTEGER NOT NULL
 )";

/// Every column of [`RUNS_DDL`].
const RUN_COLUMNS: &[&str] = &[
    "id",
    "project_id",
    "user_id",
    "change_id",
    "commit_id",
    "ref_name",
    "run_effects",
    "job_id",
    "recorded_requests_json",
    "pack_bytes",
    "created_at",
    "expires_at",
];

/// Creates the `shelter_scratch_runs` table, or rebuilds one that reuses IDs.
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(RUNS_DDL, [])).await?;
    let table = "shelter_scratch_runs";
    if !super::db::table_sql(db, table)
        .await?
        .contains("AUTOINCREMENT")
    {
        let seen = [("ci_debug_sessions", "promoted_scratch_id")];
        super::db::rebuild_table(db, table, RUNS_DDL, RUN_COLUMNS, &seen).await?;
    }
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS shelter_scratch_user_proj
         ON shelter_scratch_runs (project_id, user_id, change_id, id)",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS shelter_scratch_expires
         ON shelter_scratch_runs (expires_at)",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS shelter_scratch_job ON shelter_scratch_runs (job_id)",
        [],
    ))
    .await?;
    Ok(())
}

/// What [`remove_runs`] needs of a run.
#[derive(FromQueryResult)]
struct Stored {
    id: i64,
    project_id: ProjectId,
    change_id: String,
    ref_name: String,
    job_id: Option<i64>,
    pack_bytes: i64,
}

const STORED: &str =
    "SELECT id, project_id, change_id, ref_name, job_id, pack_bytes FROM shelter_scratch_runs";

fn storage_id(project: &ProjectId) -> StorageProjectId {
    StorageProjectId::new(*project.uuid().as_bytes())
}

/// Removes `runs` with their hidden refs, jobs, logs, and all there is to debug them. A check that is
/// running stops ([`run`]), and so do debug VMs.
async fn remove_runs(state: &AppState, runs: &[Stored]) -> ApiResult<()> {
    let storage = state.registry.storage();
    for run in runs {
        // The ref goes first: without its row, nothing would find it again before it expires.
        let project = storage_id(&run.project_id);
        storage.drop_hidden_ref(project, &run.ref_name).await?;
        let tx = state.db.begin().await?;
        tx.execute_raw(statement(
            "DELETE FROM shelter_scratch_runs WHERE id = ?",
            [run.id.into()],
        ))
        .await?;
        tx.execute_raw(statement(
            "DELETE FROM sandbox_jobs WHERE id = ? AND kind = 'scratch'",
            [run.job_id.into()],
        ))
        .await?;
        for table in ["ci_debug_tokens", "ci_debug_sessions"] {
            let sql = format!("DELETE FROM {table} WHERE job_id = ?");
            tx.execute_raw(statement(sql, [run.job_id.into()])).await?;
        }
        tx.commit().await?;
        if let Some(job) = run.job_id {
            state.runner_hub.drop_live(job);
            super::ci_debug::forget_job(state, job).await?;
        }
        if let Some(project) = state.registry.loaded(project).await {
            project.forget_hidden().await?;
        }
    }
    Ok(())
}

/// Removes the runs that expired by `now_ms`, and the scratch jobs that belong to no run.
pub(crate) async fn purge_expired(state: &AppState, now_ms: i64) -> ApiResult<usize> {
    let expired = Stored::find_by_statement(statement(
        &format!("{STORED} WHERE expires_at <= ?"),
        [now_ms.into()],
    ))
    .all(&state.db)
    .await?;
    let mut removed = 0;
    for run in &expired {
        // One that can't be removed must not keep the others. It is tried again the next time.
        match remove_runs(state, std::slice::from_ref(run)).await {
            Ok(()) => removed += 1,
            Err(err) => {
                tracing::warn!(%err, run = run.id, "failed to remove an expired scratch run");
            }
        }
    }
    state
        .db
        .execute_raw(statement(
            "DELETE FROM sandbox_jobs WHERE kind = 'scratch'
               AND NOT EXISTS (SELECT 1 FROM shelter_scratch_runs s WHERE s.job_id = sandbox_jobs.id)",
            [],
        ))
        .await?;
    Ok(removed)
}

/// Removes expired runs now and every hour.
pub fn spawn_expiry_janitor(state: AppState) {
    let hour = Duration::from_secs(3600);
    state.background.clone().every(hour, move || {
        let state = state.clone();
        async move {
            if let Err(err) = purge_expired(&state, now_millis()).await {
                tracing::warn!(%err, "failed to purge expired scratch runs");
            }
        }
    });
}

/// Makes the tree of the run the content of the local working copy.
fn bring_back_command(commit_id: &str) -> String {
    format!("shl fetch --commit {commit_id} && jj restore --from {commit_id}")
}

/// The ID in `raw`, of `len` bytes.
fn full_id(raw: &str, len: usize, what: &str) -> ApiResult<Bytes> {
    hex::decode(raw.trim())
        .ok()
        .filter(|id| id.len() == len)
        .map(Bytes::from)
        .ok_or_else(|| {
            ApiError::bad_request(
                "bad_commit_or_change",
                format!("{raw:?} is not a full {what} ID in hex"),
            )
        })
}

fn unknown_commit(id: &[u8]) -> ApiError {
    ApiError::bad_request(
        "unknown_commit",
        format!(
            "commit {} is not on the server and not in the uploaded packs",
            hex::encode(id)
        ),
    )
}

/// The packs of the hidden ref to `commit`, if `viewer` may see a scratch run of it.
async fn visible_packs(
    state: &AppState,
    viewer: &user::Model,
    project: &Project,
    commit: &[u8],
) -> ApiResult<Option<Vec<String>>> {
    let project_id = rows::project_id(project);
    let owned = state
        .db
        .query_one_raw(statement(
            "SELECT MAX(user_id = ?) FROM shelter_scratch_runs
             WHERE project_id = ? AND commit_id = ? AND expires_at > ?",
            [
                viewer.id.as_str().into(),
                project_id.as_str().into(),
                hex::encode(commit).into(),
                now_millis().into(),
            ],
        ))
        .await?
        .map(|row| row.try_get_by_index::<Option<bool>>(0))
        .transpose()?
        .flatten();
    let visible = match owned {
        None => false,
        Some(true) => true,
        Some(false) => can_maintain(&state.db, &project_id, viewer).await?,
    };
    if !visible {
        return Ok(None);
    }
    project.storage.hidden_packs(project.id, commit).await
}

/// The packs of the scratch commits among `wants` that `viewer` may fetch.
pub(crate) async fn fetchable(
    state: &AppState,
    viewer: Option<&user::Model>,
    project: &Project,
    wants: &[Bytes],
) -> ApiResult<Arc<Overlay>> {
    let mut packs = Vec::new();
    if let Some(viewer) = viewer {
        let wants: BTreeSet<&Bytes> = wants.iter().collect();
        for want in wants {
            if project.has_object(ObjectKind::Commit, want) {
                continue;
            }
            match visible_packs(state, viewer, project, want).await? {
                Some(found) => packs.extend(found),
                // Others may have it loaded.
                None => return Err(unknown_wanted(want)),
            }
        }
    }
    project.hidden_packs(&packs).await
}

/// Keeps `commit`, whose new objects are in `packs`, under the hidden ref `name` until
/// `expires_at`. `checked` is the check of the packs.
async fn publish_hidden(
    project: &Project,
    name: &str,
    commit: &Bytes,
    packs: &[String],
    checked: Option<&push::Checked>,
    expires_at: i64,
) -> ApiResult<()> {
    // Waits for the room of large packs before the lock, not under it.
    let _room = project.admit_packs(packs).await?;
    let _guard = project.write_lock.lock().await;
    for _ in 0..MAX_PUBLISH_ATTEMPTS {
        // The lock is not enough: `shelter-server prune` is another process.
        project.refresh_locked().await?;
        let seq = project.current_op().seq;
        let overlay = project.load_admitted(packs).await?;
        if !overlay.packs.is_empty() && !checked.is_some_and(|checked| checked.holds(project)) {
            break;
        }
        let hidden = HiddenRef {
            name: name.to_owned(),
            commit: commit.clone(),
            packs: overlay.packs.iter().map(|meta| meta.id.clone()).collect(),
            expires_at,
        };
        if project
            .storage
            .put_hidden_ref(project.id, seq, &hidden)
            .await?
        {
            return Ok(());
        }
    }
    Err(ApiError::conflict(
        "concurrent_push",
        "the project is being updated concurrently; try again",
    ))
}

/// The system to check a scratch commit of `project` for: this server's own, else one that a
/// remote runner has. Fails when no runner would ever take the job: one with dry runs of effects only
/// goes to a runner that may have secrets.
async fn target_system(
    state: &AppState,
    project: &project::Model,
    run_effects: bool,
) -> ApiResult<String> {
    if is_wiki(&project.path) {
        return Err(ApiError::bad_request(
            "ci_disabled",
            "A wiki has no sandbox checks",
        ));
    }
    let local = state.ci.is_some();
    let systems = if run_effects {
        ci_runners::trusted_systems(&state.db, &project.id, local).await?
    } else {
        ci_runners::eligible_systems(&state.db, &project.id, local).await?
    };
    let preferred = [ci_automation::local_system(), "x86_64-linux"];
    preferred
        .into_iter()
        .find(|system| systems.iter().any(|eligible| eligible == system))
        .map(str::to_owned)
        .or_else(|| systems.into_iter().next())
        .ok_or_else(|| {
            let missing = if run_effects {
                "no enabled remote runner that may run effects serves the project"
            } else {
                "no enabled remote runner serves the project"
            };
            ApiError::conflict(
                "no_runner",
                format!(
                    "No CI runner can take this run: sandbox CI is off on this server, and {missing}"
                ),
            )
        })
}

/// Creates a hidden scratch run of `req.commit_id` for `caller`. It replaces the earlier runs of
/// the same change: one that is still queued never starts, and none of them counts against the
/// limits any more.
pub(crate) async fn create_scratch_run(
    state: &AppState,
    caller: &user::Model,
    project_path: &ProjectPath,
    req: CreateScratchRunRequest,
) -> ApiResult<ScratchRunView> {
    let project_row = access::readable(&state.db, &caller.id, project_path.as_str()).await?;
    let system = target_system(state, &project_row, req.run_effects).await?;
    let work = &state.registry.caches().work;
    let _permit = work.admit_upload(&caller.id).await?;
    let project = state.registry.get(project_path).await?;
    project.refresh().await?;
    let commit = full_id(&req.commit_id, project.id_len(), "commit")?;
    let change_len = project.format().change_id_length as usize;
    let change_id = hex::encode(full_id(&req.change_id, change_len, "change")?);

    let published = project.has_object(ObjectKind::Commit, &commit);
    let mut packs = req.packs;
    if packs.is_empty() && !published {
        packs = visible_packs(state, caller, &project, &commit)
            .await?
            .ok_or_else(|| unknown_commit(&commit))?;
    }
    let overlay = project.load_overlay(&packs).await?;
    push::check_commits(&project, &overlay).await?;
    if !published && !overlay.commits.contains_key(&commit) {
        return Err(unknown_commit(&commit));
    }
    let sizes = overlay.packs.iter().map(|meta| meta.size + meta.memory);
    let bytes = sizes.sum::<u64>();
    let bytes = i64::try_from(bytes).unwrap_or(i64::MAX);
    // Loaded again under the lock, and a large one has the only permit for them.
    drop(overlay);

    let checked = push::check(&project, &packs, &caller.id).await?;
    push::require(&project, &packs, checked.as_ref()).await?;

    let now = now_millis();
    let expires_at = now.saturating_add(SCRATCH_TTL_MS);
    let run = reserve(
        state,
        &project_row.id,
        &caller.id,
        &change_id,
        &hex::encode(&commit),
        req.run_effects,
        bytes,
        (now, expires_at),
    )
    .await?;
    let started = async {
        publish_hidden(
            &project,
            &run.ref_name,
            &commit,
            &packs,
            checked.as_ref(),
            expires_at,
        )
        .await?;
        // Its flake could print what the caller may not read.
        require_ci_output(
            state,
            Some(&caller.id),
            &project_row.id,
            &hex::encode(&commit),
        )
        .await?;
        queue(
            state,
            caller,
            &run,
            &hex::encode(&commit),
            &system,
            req.effect.as_deref(),
        )
        .await
    }
    .await;
    if let Err(err) = started {
        if let Err(err) = remove_runs(state, std::slice::from_ref(&run)).await {
            tracing::warn!(%err, run = run.id, "failed to remove a scratch run that did not start");
        }
        return Err(err);
    }
    if let Err(err) = trim_history(state, &project_row.id, &caller.id).await {
        tracing::warn!(%err, "failed to remove replaced scratch runs");
    }
    state.runner_hub.notify_jobs();
    get_scratch_run_inner(
        state,
        &caller.id,
        &project_row.id,
        &project_row.path,
        run.id,
    )
    .await
}

/// Inserts the row of a new run, unless the current runs of the caller's other changes leave no
/// room for it. The check and the insert are one statement, so parallel requests can't pass
/// together.
#[allow(clippy::too_many_arguments)]
async fn reserve(
    state: &AppState,
    project: &ProjectId,
    user: &UserId,
    change_id: &str,
    commit_id: &str,
    run_effects: bool,
    bytes: i64,
    (now, expires_at): (i64, i64),
) -> ApiResult<Stored> {
    const CURRENT: &str = "FROM shelter_scratch_runs WHERE id IN (
             SELECT MAX(id) FROM shelter_scratch_runs
             WHERE project_id = ?1 AND user_id = ?2 AND change_id <> ?3 AND expires_at > ?7
             GROUP BY change_id)";
    let inserted = Stored::find_by_statement(statement(
        &format!(
            "INSERT INTO shelter_scratch_runs
                 (project_id, user_id, change_id, commit_id, ref_name, run_effects, pack_bytes, created_at, expires_at)
             SELECT ?1, ?2, ?3, ?4, '', ?5, ?6, ?7, ?8
             WHERE (SELECT COUNT(*) {CURRENT}) < ?9
               AND (SELECT COALESCE(SUM(pack_bytes), 0) {CURRENT}) + ?6 <= ?10
             RETURNING id, project_id, change_id, ref_name, job_id, pack_bytes"
        ),
        [
            project.as_str().into(),
            user.as_str().into(),
            change_id.into(),
            commit_id.into(),
            i64::from(run_effects).into(),
            bytes.into(),
            now.into(),
            expires_at.into(),
            MAX_SCRATCH_RUNS_PER_USER_PROJECT.into(),
            MAX_SCRATCH_BYTES_PER_USER_PROJECT.into(),
        ],
    ))
    .one(&state.db)
    .await?;
    let Some(mut run) = inserted else {
        return Err(ApiError::conflict(
            "scratch_quota_exceeded",
            format!(
                "You have scratch runs of {MAX_SCRATCH_RUNS_PER_USER_PROJECT} changes, or of 64 MiB \
                 together, in this project. Delete one, or wait until it expires"
            ),
        ));
    };
    // The jobs of earlier versions named their refs `scratch-<job>`.
    run.ref_name = format!("scratch/{}", run.id);
    state
        .db
        .execute_raw(statement(
            "UPDATE shelter_scratch_runs SET ref_name = ? WHERE id = ?",
            [run.ref_name.as_str().into(), run.id.into()],
        ))
        .await?;
    Ok(run)
}

/// Queues the job of `run`, and drops the queued jobs of the runs it replaces.
async fn queue(
    state: &AppState,
    caller: &user::Model,
    run: &Stored,
    commit_id: &str,
    system: &str,
    effect: Option<&str>,
) -> ApiResult<()> {
    let tx = state.db.begin().await?;
    tx.execute_raw(statement(
        "UPDATE sandbox_jobs SET status = 'superseded'
         WHERE kind = 'scratch' AND status = 'queued' AND id IN (
             SELECT job_id FROM shelter_scratch_runs
             WHERE project_id = ? AND user_id = ? AND change_id = ? AND id < ?)",
        [
            run.project_id.as_str().into(),
            caller.id.as_str().into(),
            run.change_id.as_str().into(),
            run.id.into(),
        ],
    ))
    .await?;
    tx.execute_raw(statement(
        "INSERT INTO sandbox_jobs
             (project_id, kind, job_key, commit_id, target_system, effect_name)
         VALUES (?, 'scratch', ?, ?, ?, ?)",
        [
            run.project_id.as_str().into(),
            run.ref_name.as_str().into(),
            commit_id.into(),
            system.into(),
            effect.into(),
        ],
    ))
    .await?;
    tx.execute_raw(statement(
        "UPDATE shelter_scratch_runs SET job_id = (
             SELECT id FROM sandbox_jobs WHERE project_id = ? AND kind = 'scratch' AND job_key = ?)
         WHERE id = ?",
        [
            run.project_id.as_str().into(),
            run.ref_name.as_str().into(),
            run.id.into(),
        ],
    ))
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Removes the replaced runs of `user` in `project` that exceed [`MAX_HISTORY`], or that don't fit
/// beside the newer ones in [`MAX_SCRATCH_BYTES_PER_USER_PROJECT`].
async fn trim_history(state: &AppState, project: &ProjectId, user: &UserId) -> ApiResult<()> {
    let runs = Stored::find_by_statement(statement(
        &format!("{STORED} WHERE project_id = ? AND user_id = ? ORDER BY id DESC"),
        [project.as_str().into(), user.as_str().into()],
    ))
    .all(&state.db)
    .await?;
    let mut kept: HashMap<&str, usize> = HashMap::new();
    let mut replaced = Vec::new();
    let mut bytes = 0i64;
    for run in &runs {
        let count = kept.entry(&run.change_id).or_default();
        *count += 1;
        if *count == 1 {
            bytes = bytes.saturating_add(run.pack_bytes);
        } else {
            replaced.push((run.id, *count));
        }
    }
    let mut removed = BTreeSet::new();
    for (id, count) in replaced {
        let size = runs
            .iter()
            .find(|run| run.id == id)
            .map_or(0, |run| run.pack_bytes);
        let total = bytes.saturating_add(size);
        if count > MAX_HISTORY || total > MAX_SCRATCH_BYTES_PER_USER_PROJECT {
            removed.insert(id);
        } else {
            bytes = total;
        }
    }
    let removed: Vec<Stored> = runs
        .into_iter()
        .filter(|run| removed.contains(&run.id))
        .collect();
    remove_runs(state, &removed).await
}

/// Deletes a run of the caller, or of anyone for a maintainer. A check that is running stops.
pub(crate) async fn delete_run(
    state: &AppState,
    caller: &user::Model,
    project_path: &ProjectPath,
    scratch_id: i64,
) -> ApiResult<()> {
    let project = access::readable(&state.db, &caller.id, project_path.as_str()).await?;
    run_owner(state, caller, &project.id, scratch_id).await?;
    let runs = Stored::find_by_statement(statement(
        &format!("{STORED} WHERE id = ?"),
        [scratch_id.into()],
    ))
    .all(&state.db)
    .await?;
    remove_runs(state, &runs).await
}

/// Removes the runs of the banned `user` that wait or run. Those that ended stay until they expire.
pub(crate) async fn stop_runs_of(state: &AppState, user: &UserId) -> ApiResult<()> {
    let runs = Stored::find_by_statement(statement(
        &format!(
            "{STORED} WHERE user_id = ? AND job_id IN
               (SELECT id FROM sandbox_jobs WHERE status IN ('queued', 'running'))"
        ),
        [user.as_str().into()],
    ))
    .all(&state.db)
    .await?;
    remove_runs(state, &runs).await
}

/// The key of the live output of the scratch job `job_id`, in place of a proposal's ID.
pub(super) fn live_key(job_id: i64) -> String {
    format!("job:{job_id}")
}

/// Runs the scratch job `job` on this server, streaming its output. It stops when the run is
/// deleted.
pub(super) async fn run(state: &AppState, runner: &Runner, job: &Job) -> anyhow::Result<Outcome> {
    let updates = ci::live_updates(runner, live_key(job.id), &job.commit_id);
    tokio::select! {
        outcome = run_checks(state, runner, job, &updates) => outcome,
        () = deleted(state, job.id) => anyhow::bail!("The scratch run was deleted"),
    }
}

/// Waits until the job `job_id` is gone.
async fn deleted(state: &AppState, job_id: i64) {
    loop {
        tokio::time::sleep(DELETED_POLL).await;
        let row = state.db.query_one_raw(statement(
            "SELECT 1 FROM sandbox_jobs WHERE id = ?",
            [job_id.into()],
        ));
        if matches!(row.await, Ok(None)) {
            return;
        }
    }
}

async fn run_checks(
    state: &AppState,
    runner: &Runner,
    job: &Job,
    updates: &RunUpdates,
) -> anyhow::Result<Outcome> {
    let checkout = ci::export_source(state, &job.project_id, &job.commit_id).await?;
    if !checkout.has_nix_entrypoint()? {
        return Ok(Outcome::without_manifest(
            CheckStatus::Passed,
            ci::NO_FLAKE.into(),
        ));
    }
    updates.send_replace(Arc::new(LiveRunState {
        run: CheckRun::running("Preparing locked dependencies…".into()),
        graph: None,
    }));
    let vm = guest::start(
        state,
        runner,
        &checkout,
        Some(job.id),
        None,
        CacheAccess::Read,
    )
    .await?;
    let (mut status, mut log, _, build_graph) =
        guest::check_with_options(&vm, &[], true, Some(updates)).await;
    if matches!(status, CheckStatus::Failed | CheckStatus::TimedOut) {
        super::ci_debug::capture_failure_snapshot(
            state,
            job.id,
            &job.project_id,
            &job.commit_id,
            &job.target_system,
            &vm,
            build_graph.as_deref(),
        )
        .await;
    }
    if status == CheckStatus::Passed {
        let dry_run = dry_run(state, runner, &vm, job)
            .await
            .unwrap_or_else(|error| {
                Some((
                    CheckStatus::Error,
                    format!("The dry run did not start: {error:#}"),
                ))
            });
        if let Some((ended, output)) = dry_run {
            status = ended;
            if !log.is_empty() && !log.ends_with('\n') {
                log.push('\n');
            }
            log.push_str(&output);
        }
    }
    vm.close().await;
    let mut outcome = Outcome::without_manifest(status, log);
    outcome.build_graph = build_graph;
    Ok(outcome)
}

/// Runs the effects of the scratch job `job` as a dry run in `vm`, where its checks passed, and
/// records the requests they make. Gives the status and the output, or `None` if the run is
/// without effects.
async fn dry_run(
    state: &AppState,
    runner: &Runner,
    vm: &guest::PreparedGuest,
    job: &Job,
) -> anyhow::Result<Option<(CheckStatus, String)>> {
    let owner = state
        .db
        .query_one_raw(statement(
            "SELECT user_id FROM shelter_scratch_runs WHERE job_id = ? AND run_effects = 1",
            [job.id.into()],
        ))
        .await?;
    let Some(owner) = owner else {
        return Ok(None);
    };
    let owner: UserId = owner.try_get_by_index(0)?;
    let ended = ci_effects::run_dry(
        state,
        runner,
        vm,
        job.id,
        &job.project_id,
        &job.commit_id,
        job.effect_name.as_deref(),
        &owner,
    )
    .await?;
    store_requests(&state.db, job.id, &ended.recorded_requests).await?;
    Ok(Some((ended.status, ended.log)))
}

async fn store_requests(
    db: &DatabaseConnection,
    job_id: i64,
    requests: &[RecordedSinkRequest],
) -> anyhow::Result<()> {
    db.execute_raw(statement(
        "UPDATE shelter_scratch_runs SET recorded_requests_json = ? WHERE job_id = ?",
        [serde_json::to_string(requests)?.into(), job_id.into()],
    ))
    .await?;
    Ok(())
}

/// Records what the dry run of the scratch job `job_id` sent on a remote runner: the JSON of its
/// requests.
pub(super) async fn record_requests(
    db: &DatabaseConnection,
    job_id: i64,
    json: &str,
) -> anyhow::Result<()> {
    let requests: Vec<RecordedSinkRequest> =
        serde_json::from_str(json).context("The runner's recorded requests are malformed")?;
    store_requests(db, job_id, &requests).await
}

/// The columns of a [`Row`]. `?1` is whether to read the output: lists don't check who may see it.
const VIEW: &str = "SELECT s.id, s.job_id, s.change_id, s.commit_id, s.ref_name, s.run_effects,
            CASE WHEN ?1 THEN s.recorded_requests_json END AS recorded_requests_json,
            s.created_at, s.expires_at,
            j.status, j.target_system, j.effect_name, CASE WHEN ?1 THEN j.log END AS log
     FROM shelter_scratch_runs s LEFT JOIN sandbox_jobs j ON j.id = s.job_id";

#[derive(FromQueryResult)]
struct Row {
    id: i64,
    job_id: Option<i64>,
    change_id: String,
    commit_id: String,
    ref_name: String,
    run_effects: i64,
    recorded_requests_json: Option<String>,
    created_at: i64,
    expires_at: i64,
    status: Option<String>,
    target_system: Option<String>,
    effect_name: Option<String>,
    log: Option<String>,
}

impl Row {
    fn view(self, state: &AppState, project_path: &str) -> ApiResult<ScratchRunView> {
        let origin = state.auth_runtime.origin.trim_end_matches('/');
        let time = |millis| {
            DateTime::from_timestamp_millis(millis)
                .ok_or_else(|| ApiError::internal("a scratch run has a bad time"))
        };
        let recorded_requests = self
            .recorded_requests_json
            .map(|json| serde_json::from_str(&json).map_err(ApiError::internal))
            .transpose()?;
        Ok(ScratchRunView {
            id: self.id,
            job_id: self.job_id,
            project_path: project_path.to_owned(),
            change_id: self.change_id,
            url: format!("{origin}/{project_path}/scratch/{}", self.id),
            jj_bring_back_command: bring_back_command(&self.commit_id),
            commit_id: self.commit_id,
            ref_name: self.ref_name,
            run_effects: self.run_effects != 0,
            effect: self.effect_name,
            target_system: self.target_system,
            // Without a job, the server stopped before it queued one.
            status: self.status.unwrap_or_else(|| "error".to_owned()),
            log: self.log.filter(|log| !log.is_empty()),
            recorded_requests,
            created_at: time(self.created_at)?,
            expires_at: time(self.expires_at)?,
        })
    }
}

fn not_found() -> ApiError {
    ApiError::not_found("scratch_not_found", "Scratch run not found")
}

/// The run `scratch_id` of `user_id`, for themselves ([`read_run`]).
pub(crate) async fn get_scratch_run_inner(
    state: &AppState,
    user_id: &UserId,
    project_id: &ProjectId,
    project_path: &str,
    scratch_id: i64,
) -> ApiResult<ScratchRunView> {
    let run = read_run(
        state,
        user_id,
        user_id,
        project_id,
        project_path,
        scratch_id,
    )
    .await?;
    Ok(run.0)
}

/// The run `scratch_id` of `owner` for `viewer`, with its output so far, and whether `viewer` may
/// see that. Else the log only says why not.
async fn read_run(
    state: &AppState,
    viewer: &UserId,
    owner: &UserId,
    project_id: &ProjectId,
    project_path: &str,
    scratch_id: i64,
) -> ApiResult<(ScratchRunView, bool)> {
    let row = Row::find_by_statement(statement(
        &format!(
            "{VIEW} WHERE s.id = ?2 AND s.project_id = ?3 AND s.user_id = ?4 AND s.expires_at > ?5"
        ),
        [
            true.into(),
            scratch_id.into(),
            project_id.as_str().into(),
            owner.as_str().into(),
            now_millis().into(),
        ],
    ))
    .one(&state.db)
    .await?
    .ok_or_else(not_found)?;
    let mut view = row.view(state, project_path)?;
    let audience = OutputAudience::of(state, project_id, &view.commit_id).await?;
    if let Some(refusal) = audience.refusal(&state.db, Some(viewer)).await? {
        view.log = Some(refusal);
        view.recorded_requests = None;
        return Ok((view, false));
    }
    if view.status == "running"
        && let Some(job) = view.job_id
        && let Some(live) = ci::subscribe_live(state, &live_key(job), &view.commit_id)
    {
        let log = live.borrow().run.log.clone();
        view.log = Some(log).filter(|log| !log.is_empty());
    }
    Ok((view, true))
}

pub(crate) async fn list_scratch_runs_inner(
    state: &AppState,
    user_id: &UserId,
    project_id: &ProjectId,
    project_path: &str,
    limit: u64,
) -> ApiResult<Vec<ScratchRunView>> {
    let limit = i64::try_from(limit.clamp(1, 50)).unwrap_or(20);
    let rows = Row::find_by_statement(statement(
        &format!(
            "{VIEW} WHERE s.project_id = ?2 AND s.user_id = ?3 AND s.expires_at > ?4
             ORDER BY s.id DESC LIMIT ?5"
        ),
        [
            false.into(),
            project_id.as_str().into(),
            user_id.as_str().into(),
            now_millis().into(),
            limit.into(),
        ],
    ))
    .all(&state.db)
    .await?;
    rows.into_iter()
        .map(|row| row.view(state, project_path))
        .collect()
}

/// The path of a file in the repository, as a user typed it.
fn file_path(raw: &str) -> ApiResult<RepoPathBuf> {
    let path = RepoPathBuf::from_relative_path(raw.trim()).map_err(|err| {
        ApiError::bad_request("bad_file_path", format!("Invalid file path: {err}"))
    })?;
    if path.is_root() {
        return Err(ApiError::bad_request(
            "bad_file_path",
            "File path cannot be empty",
        ));
    }
    Ok(path)
}

/// Runs an existing scratch run of `caller` again. Edited files go into a new hidden commit on top
/// of its own, signed by the server.
pub(crate) async fn rerun_inner(
    state: &AppState,
    caller: &user::Model,
    project_path: &ProjectPath,
    scratch_id: i64,
    req: RerunScratchRequest,
) -> ApiResult<ScratchRunView> {
    let project_row = access::readable(&state.db, &caller.id, project_path.as_str()).await?;
    let prev = get_scratch_run_inner(
        state,
        &caller.id,
        &project_row.id,
        &project_row.path,
        scratch_id,
    )
    .await?;
    let parent = CommitId::try_from_hex(&prev.commit_id)
        .ok_or_else(|| ApiError::internal("a scratch run has a malformed commit ID"))?;
    let mut files = BTreeMap::new();
    for edit in req.edits {
        files.insert(
            file_path(&edit.file_path)?,
            Bytes::from(edit.content.into_bytes()),
        );
    }
    if files.len() > MAX_WORKBENCH_FILES {
        return Err(ApiError::too_large(format!(
            "a run can change up to {MAX_WORKBENCH_FILES} files"
        )));
    }
    // Before anything is written.
    let run_effects = req.run_effects.unwrap_or(prev.run_effects);
    target_system(state, &project_row, run_effects).await?;
    let (commit_id, packs) = if files.is_empty() {
        (parent, Vec::new())
    } else {
        let snapshot = state.registry.snapshot(project_path).await?;
        let paths: Vec<_> = files
            .keys()
            .map(|path| path.as_internal_file_string())
            .collect();
        let commit = NewCommit {
            parent,
            description: format!("scratch edit: {}", paths.join(", ")),
            files: files.into_iter().collect(),
            change_id: None,
        };
        let written = server_commit::write(state, &snapshot, caller, commit).await?;
        (written.id, written.packs)
    };
    create_scratch_run(
        state,
        caller,
        project_path,
        CreateScratchRunRequest {
            commit_id: commit_id.hex(),
            change_id: prev.change_id,
            run_effects,
            effect: prev.effect.filter(|_| run_effects),
            packs,
        },
    )
    .await
}

/// Lists the caller's active scratch runs for a project, without their logs.
#[treat::rpc(browser)]
pub async fn project_scratch_runs(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    limit: Option<u64>,
) -> ApiResult<Vec<ScratchRunView>> {
    let project_row = access::readable(&state.db, &viewer.user().id, &path).await?;
    list_scratch_runs_inner(
        state,
        &viewer.user().id,
        &project_row.id,
        &project_row.path,
        limit.unwrap_or(20),
    )
    .await
}

/// Starts a scratch run from an existing commit in the project (browser RPC). `effect` limits a
/// dry run of the effects to one of them.
#[treat::rpc(browser)]
pub async fn start_scratch_run(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit_id: String,
    change_id: String,
    run_effects: bool,
    effect: Option<String>,
) -> ApiResult<ScratchRunView> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    create_scratch_run(
        state,
        viewer.user(),
        &project_path,
        CreateScratchRunRequest {
            commit_id,
            change_id,
            run_effects,
            effect,
            packs: Vec::new(),
        },
    )
    .await
}

/// Runs a scratch run again, with the edits of its files, if any.
#[treat::rpc(browser)]
pub async fn rerun_scratch(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    scratch_id: i64,
    input: RerunScratchRequest,
) -> ApiResult<ScratchRunView> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    rerun_inner(state, viewer.user(), &project_path, scratch_id, input).await
}

/// Deletes a scratch run with its log and its hidden commit.
#[treat::rpc(browser)]
pub async fn delete_scratch_run(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    scratch_id: i64,
) -> ApiResult<()> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    delete_run(state, viewer.user(), &project_path, scratch_id).await
}

/// Maximum number of editable paths listed in the scratch workbench file picker.
const MAX_WORKBENCH_FILES: usize = 128;
/// Maximum file size loaded into the browser scratch editor (512 KiB).
const MAX_WORKBENCH_FILE_BYTES: u64 = 512 << 10;

/// The owner of a run that `viewer` may see: their own, or anyone's for a maintainer.
async fn run_owner(
    state: &AppState,
    viewer: &user::Model,
    project_id: &ProjectId,
    scratch_id: i64,
) -> ApiResult<UserId> {
    let owner: UserId = state
        .db
        .query_one_raw(statement(
            "SELECT user_id FROM shelter_scratch_runs
             WHERE id = ? AND project_id = ? AND expires_at > ?",
            [
                scratch_id.into(),
                project_id.as_str().into(),
                now_millis().into(),
            ],
        ))
        .await?
        .ok_or_else(not_found)?
        .try_get_by_index(0)?;
    if owner != viewer.id && !can_maintain(&state.db, project_id, viewer).await? {
        return Err(not_found());
    }
    Ok(owner)
}

/// The place of `path` in the file picker: Nix files and those at the root come first.
fn picker_rank(path: &str) -> u8 {
    match path {
        "flake.nix" => 0,
        "flake.lock" => 1,
        path if path.ends_with(".nix") => 2,
        path if !path.contains('/') => 3,
        _ => 4,
    }
}

/// The first [`MAX_WORKBENCH_FILES`] files of a commit that the editor can load.
async fn editable_files(
    state: &AppState,
    project_path: &ProjectPath,
    commit_hex: &str,
) -> ApiResult<Vec<String>> {
    let commit_id = CommitId::try_from_hex(commit_hex)
        .ok_or_else(|| ApiError::internal("a scratch run has a malformed commit ID"))?;
    let snapshot = state.registry.snapshot(project_path).await?;
    let project = snapshot.project().clone();
    let repo = snapshot.repo().clone();
    let timeout = project.limits().revset_timeout;
    job::run(&project, Some(timeout), move || {
        futures::executor::block_on(async {
            let store = repo.store();
            let commit = store
                .get_commit_async(&commit_id)
                .await
                .map_err(backend_err)?;
            let backend = ShelterBackend::of(store);
            let mut files = BTreeSet::new();
            for (path, value) in commit.tree().entries() {
                job::check()?;
                let value = value.map_err(backend_err)?;
                let Some(Some(TreeValue::File { id, .. })) = value.as_resolved() else {
                    continue;
                };
                let path = path.as_internal_file_string().to_owned();
                files.insert((picker_rank(&path), path, id.clone()));
                if files.len() > MAX_WORKBENCH_FILES {
                    files.pop_last();
                }
            }
            let mut paths = Vec::with_capacity(files.len());
            for (_, path, id) in files {
                if backend.file_size(&id).await.map_err(backend_err)? <= MAX_WORKBENCH_FILE_BYTES {
                    paths.push(path);
                }
            }
            Ok::<_, ApiError>(paths)
        })
    })
    .await
}

/// Loads the scratch run workbench: the run, its build steps, the files to edit, and the other
/// runs of the change.
#[treat::rpc(browser)]
pub async fn scratch_run_workbench(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    scratch_id: i64,
) -> ApiResult<ScratchRunWorkbench> {
    workbench(state, viewer.user(), &path, scratch_id).await
}

async fn workbench(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
    scratch_id: i64,
) -> ApiResult<ScratchRunWorkbench> {
    let project_path = access::project_path(state, &viewer.id, path).await?;
    let project_row = access::readable(&state.db, &viewer.id, project_path.as_str()).await?;
    let owner = run_owner(state, viewer, &project_row.id, scratch_id).await?;
    let (run, visible) = read_run(
        state,
        &viewer.id,
        &owner,
        &project_row.id,
        &project_row.path,
        scratch_id,
    )
    .await?;
    let graph: Option<String> = state
        .db
        .query_one_raw(statement(
            "SELECT build_graph FROM sandbox_jobs WHERE id = ?",
            [run.job_id.into()],
        ))
        .await?
        .map(|row| row.try_get_by_index(0))
        .transpose()?
        .flatten();
    let graph = graph
        .filter(|_| visible)
        .map(|json| BuildGraph::parse(&json).map_err(ApiError::internal))
        .transpose()?;
    let files = editable_files(state, &project_path, &run.commit_id).await?;
    let history = Row::find_by_statement(statement(
        &format!(
            "{VIEW} WHERE s.project_id = ?2 AND s.user_id = ?3 AND s.change_id = ?4 AND s.expires_at > ?5
             ORDER BY s.id DESC"
        ),
        [
            false.into(),
            project_row.id.as_str().into(),
            owner.as_str().into(),
            run.change_id.as_str().into(),
            now_millis().into(),
        ],
    ))
    .all(&state.db)
    .await?
    .into_iter()
    .map(|row| row.view(state, &project_row.path))
    .collect::<ApiResult<Vec<_>>>()?;
    Ok(ScratchRunWorkbench {
        run,
        graph,
        is_owner: owner == viewer.id,
        files,
        history,
    })
}

/// The events of the run `scratch_id` until it ends, for `viewer`, who may see it now.
pub(crate) async fn follow(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
    scratch_id: i64,
) -> treat::Result<impl futures::Stream<Item = ci::CheckStreamEvent> + use<>> {
    let project = access::readable(&state.db, &viewer.id, path)
        .await
        .map_err(ApiError::into_error)?;
    let owner = run_owner(state, viewer, &project.id, scratch_id)
        .await
        .map_err(ApiError::into_error)?;
    let read = read_run(
        state,
        &viewer.id,
        &owner,
        &project.id,
        &project.path,
        scratch_id,
    );
    let (run, _) = read.await.map_err(ApiError::into_error)?;
    let job = run.job_id.ok_or_else(treat::not_found)?;
    let followed = ci::Followed::Scratch(job);
    ci::follow_run(state, &viewer.id, &project.id, followed, &run.commit_id).await
}

/// Reads a single UTF-8 file from a scratch run's commit for the browser editor.
#[treat::rpc(browser)]
pub async fn read_scratch_file(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    scratch_id: i64,
    file_path: String,
) -> ApiResult<String> {
    let viewer = viewer.user();
    let project_path = access::project_path(state, &viewer.id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.id, project_path.as_str()).await?;
    let owner = run_owner(state, viewer, &project_row.id, scratch_id).await?;
    let (run, _) = read_run(
        state,
        &viewer.id,
        &owner,
        &project_row.id,
        &project_row.path,
        scratch_id,
    )
    .await?;
    let repo_path = self::file_path(&file_path)?;
    let commit_id = CommitId::try_from_hex(&run.commit_id)
        .ok_or_else(|| ApiError::internal("a scratch run has a malformed commit ID"))?;
    let snapshot = state.registry.snapshot(&project_path).await?;
    let read = snapshot
        .read_path(
            &commit_id,
            &repo_path,
            Some(MAX_WORKBENCH_FILE_BYTES as usize),
        )
        .await?;
    let PathRead::File(file) = read else {
        return Err(ApiError::not_found(
            "file_not_found",
            "File does not exist in this scratch commit",
        ));
    };
    if file.kind != EntryKind::File {
        return Err(ApiError::bad_request(
            "not_a_file",
            "Only regular files can be edited in the scratch workbench",
        ));
    }
    if file.truncated {
        return Err(ApiError::bad_request(
            "file_too_large",
            "File exceeds the 512 KiB browser editor limit",
        ));
    }
    files::text(&file.bytes).map(str::to_owned).ok_or_else(|| {
        ApiError::bad_request(
            "binary_file",
            "Binary files cannot be edited in the scratch workbench",
        )
    })
}

/// Promotes a passing scratch run's commit into an open anonymous proposal on the project.
#[treat::rpc(browser)]
pub async fn promote_scratch_to_proposal(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    scratch_id: i64,
    title: String,
    body: String,
) -> ApiResult<i64> {
    promote(state, viewer.user(), &path, scratch_id, title, body).await
}

async fn promote(
    state: &AppState,
    caller: &user::Model,
    path: &str,
    scratch_id: i64,
    title: String,
    body: String,
) -> ApiResult<i64> {
    let project_path = access::project_path(state, &caller.id, path).await?;
    let project_row = access::readable(&state.db, &caller.id, project_path.as_str()).await?;
    let run = get_scratch_run_inner(
        state,
        &caller.id,
        &project_row.id,
        &project_row.path,
        scratch_id,
    )
    .await?;
    if run.status != "passed" {
        return Err(ApiError::conflict(
            "scratch_not_passed",
            "Only a scratch run that passed can become a proposal",
        ));
    }
    let project = state.registry.get(&project_path).await?;
    let commit = full_id(&run.commit_id, project.id_len(), "commit")?;
    let packs = project.storage.hidden_packs(project.id, &commit).await?;
    let created = proposal_service::create(
        state,
        caller,
        &project_path,
        CreateProposal {
            title,
            body,
            to_bookmark: None,
            draft: false,
            cuts: Vec::new(),
            closes: Vec::new(),
            source: ProposalSource::Anonymous(AnonymousSource {
                head_commit_id: run.commit_id,
                packs: packs.unwrap_or_default(),
            }),
        },
    )
    .await?;
    Ok(created.proposal.number)
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message as _;
    use serde_json::{Value, json};
    use shelter_proto::pb;

    use crate::server::accounts::{self, AccountChange};
    use crate::server::project_data::ProjectFiles;
    use crate::server::prune;
    use crate::server::storage::UPLOAD_GRACE;
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::{TestUser, project_uri, send_as, update};

    async fn add_runner(f: &ProjectFixture, system: &str) {
        f.state
            .db
            .execute_raw(statement(
                "INSERT INTO ci_runners (id, name, token_hash, systems, created_by, created_at, owner_id)
                 VALUES (?1, ?1, ?1, json_array(?1), 'test', 0, 'server')",
                [system.into()],
            ))
            .await
            .unwrap();
    }

    /// A project with a runner and the trunk commit `base`.
    async fn project() -> (ProjectFixture, Bytes) {
        let f = ProjectFixture::new("alice/scratch").await;
        add_runner(&f, "x86_64-linux").await;
        let mut objects = Objects::new();
        let files = [("flake.nix", "{ outputs = _: { }; }"), ("a.txt", "a\n")];
        let base = objects.commit_files(1, &[], "base", &files);
        f.push(objects, vec![update("main", None, Some(&base))])
            .await;
        (f, base)
    }

    fn request(commit: &Bytes, seed: u8, packs: &[&String]) -> Value {
        json!({
            "commit_id": hex::encode(commit),
            "change_id": hex::encode([seed; 16]),
            "packs": packs,
        })
    }

    /// Uploads a commit of `files` on `parent` and starts a run of it, as `shl ci run` does.
    async fn start(
        f: &ProjectFixture,
        parent: &Bytes,
        seed: u8,
        files: &[(&str, &str)],
    ) -> (Bytes, i64) {
        let mut objects = Objects::new();
        let commit = objects.commit_files(seed, &[parent], "work", files);
        let pack = f.upload(objects).await;
        let body = request(&commit, seed, &[&pack]);
        let (status, run) = f
            .rest(&f.alice, "POST", "scratch-runs", &[], Some(body))
            .await;
        assert_eq!(status, 201, "{run}");
        assert_eq!(run["status"], "queued");
        (commit, run["id"].as_i64().unwrap())
    }

    /// The content of `name` in the source that a check of `commit` gets.
    async fn exported(state: &AppState, commit: &Bytes, name: &str) -> anyhow::Result<String> {
        let row = access::readable(&state.db, None::<&UserId>, "alice/scratch").await;
        let id = match row {
            Ok(row) => row.id,
            Err(_) => state
                .db
                .query_one_raw(statement("SELECT id FROM projects", []))
                .await?
                .unwrap()
                .try_get_by_index(0)?,
        };
        let checkout = ci::export_source(state, &id, &hex::encode(commit)).await?;
        Ok(std::fs::read_to_string(checkout.source().join(name))?)
    }

    async fn fetch(f: &ProjectFixture, user: &TestUser, commit: &Bytes) -> (u16, usize) {
        let request = pb::FetchRequest {
            bookmarks: vec!["pr-1".into()],
            skip_tags: true,
            wants: vec![commit.clone()],
            ..Default::default()
        };
        let uri = format!("{}/fetch", project_uri(f.path));
        let bearer = user.bearer();
        let reply = send_as(&f.app, "POST", &uri, Some(&bearer), request.encode_to_vec()).await;
        (reply.status.as_u16(), reply.body.len())
    }

    async fn count(f: &ProjectFixture, table: &str) -> i64 {
        let sql = format!("SELECT COUNT(*) FROM {table}");
        let row = f.state.db.query_one_raw(statement(&sql, [])).await.unwrap();
        row.unwrap().try_get_by_index(0).unwrap()
    }

    #[tokio::test]
    async fn a_new_commit_runs_hidden_and_survives_a_prune_until_it_expires() {
        let (f, base) = project().await;
        // An abandoned bookmark holds the only published copy of a file that the commit uses, so
        // the server drops it from the upload.
        let mut objects = Objects::new();
        let old = objects.commit_files(7, &[&base], "old", &[("b.txt", "shared\n")]);
        f.push(objects, vec![update("old", None, Some(&old))]).await;
        f.push(Objects::new(), vec![update("old", Some(&old), None)])
            .await;

        let files = [
            ("flake.nix", "{ }"),
            ("b.txt", "shared\n"),
            ("c.txt", "new\n"),
        ];
        let (commit, run) = start(&f, &base, 2, &files).await;
        assert_eq!(exported(&f.state, &commit, "c.txt").await.unwrap(), "new\n");
        assert_eq!(
            exported(&f.state, &commit, "b.txt").await.unwrap(),
            "shared\n"
        );

        // Nothing shows it, and only its owner and the maintainers can fetch it.
        let project = f.project().await;
        assert!(!project.has_object(ObjectKind::Commit, &commit));
        assert_eq!(f.view().await.bookmarks.len(), 1);
        let snapshot = f.state.registry.snapshot(&f.project_path()).await.unwrap();
        assert!(snapshot.resolve(&hex::encode(&commit)).await.is_err());
        assert_eq!(fetch(&f, &f.bob, &commit).await.0, 404);
        assert_eq!(fetch(&f, &f.dave, &commit).await.0, 200);
        let (status, fetched) = fetch(&f, &f.alice, &commit).await;
        assert_eq!(status, 200);
        assert!(
            fetched > fetch(&f, &f.alice, &base).await.1,
            "the new objects are missing"
        );

        // The packs outlive the grace period of uploads, and the objects a prune.
        let storage = f.store.storage.clone();
        let later = now_millis() + UPLOAD_GRACE.as_millis() as i64 + 1000;
        assert_eq!(storage.release_expired(later).await.unwrap().packs, 0);
        let report = prune::prune(storage.clone(), &f.project_path(), false)
            .await
            .unwrap();
        assert_eq!(report.removed_commits, 1);
        assert_eq!(
            exported(&f.state, &commit, "b.txt").await.unwrap(),
            "shared\n"
        );
        // Also in a process that has loaded nothing yet.
        let restarted = f.store.state(Default::default()).await;
        let snapshot = restarted
            .registry
            .snapshot(&f.project_path())
            .await
            .unwrap();
        let archive = snapshot
            .archive(&CommitId::new(commit.to_vec()), "source")
            .await;
        assert!(
            !archive.unwrap().bytes.is_empty(),
            "a remote runner needs the source"
        );
        assert_eq!(
            exported(&restarted, &commit, "b.txt").await.unwrap(),
            "shared\n"
        );
        assert_eq!(
            exported(&restarted, &commit, "c.txt").await.unwrap(),
            "new\n"
        );

        let expiry = now_millis() + SCRATCH_TTL_MS + 1000;
        assert_eq!(purge_expired(&f.state, now_millis()).await.unwrap(), 0);
        assert_eq!(purge_expired(&f.state, expiry).await.unwrap(), 1);
        assert_eq!(count(&f, "shelter_scratch_runs").await, 0);
        assert_eq!(count(&f, "sandbox_jobs WHERE kind = 'scratch'").await, 0);
        assert!(exported(&f.state, &commit, "c.txt").await.is_err());
        assert_eq!(fetch(&f, &f.alice, &commit).await.0, 404);
        assert!(storage.release_expired(expiry).await.unwrap().packs >= 1);
        assert_eq!(f.store.pack_ids(project.id).await.len(), 1);
        let gone = f
            .rest(&f.alice, "GET", &format!("scratch-runs/{run}"), &[], None)
            .await;
        assert_eq!(gone.0, 404);
    }

    #[tokio::test]
    async fn an_edit_builds_on_a_hidden_commit_and_only_a_passing_run_is_promoted() {
        let (f, base) = project().await;
        let (first_commit, first) =
            start(&f, &base, 2, &[("flake.nix", "{ }"), ("c.txt", "1\n")]).await;
        let edit =
            json!({ "edits": [{ "filePath": "c.txt", "content": "2\n" }], "runEffects": null });
        let uri = format!("scratch-runs/{first}/rerun");
        let (status, run) = f.rest(&f.alice, "POST", &uri, &[], Some(edit)).await;
        assert_eq!(status, 201, "{run}");
        let commit = Bytes::from(hex::decode(run["commitId"].as_str().unwrap()).unwrap());
        let second = run["id"].as_i64().unwrap();
        assert_eq!(exported(&f.state, &commit, "c.txt").await.unwrap(), "2\n");
        let project_row = access::readable(&f.state.db, &f.alice.user.id, f.path)
            .await
            .unwrap();
        let replaced =
            get_scratch_run_inner(&f.state, &f.alice.user.id, &project_row.id, f.path, first);
        assert_eq!(replaced.await.unwrap().status, "superseded");

        // The edit doesn't need the run that it was made on.
        let uri = format!("scratch-runs/{first}");
        assert_eq!(
            f.rest_reply(&f.bob, "DELETE", &uri, &[], None).await.status,
            404
        );
        assert_eq!(
            f.rest_reply(&f.alice, "DELETE", &uri, &[], None)
                .await
                .status,
            204
        );
        let storage = f.store.storage.clone();
        prune::prune(storage.clone(), &f.project_path(), false)
            .await
            .unwrap();
        let restarted = f.store.state(Default::default()).await;
        assert_eq!(exported(&restarted, &commit, "c.txt").await.unwrap(), "2\n");
        assert_eq!(
            exported(&restarted, &commit, "flake.nix").await.unwrap(),
            "{ }"
        );
        assert_eq!(fetch(&f, &f.alice, &first_commit).await.0, 404);

        let user = &f.alice.user;
        let promoted = || {
            promote(
                &f.state,
                user,
                f.path,
                second,
                "Title".into(),
                String::new(),
            )
        };
        assert_eq!(promoted().await.unwrap_err().code, "scratch_not_passed");
        let passed = statement(
            "UPDATE sandbox_jobs SET status = 'passed' WHERE status = 'queued'",
            [],
        );
        f.state.db.execute_raw(passed).await.unwrap();
        let number = promoted().await.unwrap();
        assert_eq!(
            f.revisions(number).await[0].head_commit_id,
            hex::encode(&commit)
        );
        assert!(f.project().await.has_object(ObjectKind::Commit, &commit));
        let path = f.project_path();
        delete_run(&f.state, user, &path, second).await.unwrap();
        storage
            .release_expired(now_millis() + SCRATCH_TTL_MS)
            .await
            .unwrap();
        assert_eq!(exported(&f.state, &commit, "c.txt").await.unwrap(), "2\n");
    }

    #[tokio::test]
    async fn a_deleted_run_leaves_nothing_to_the_next_job() {
        let (f, base) = project().await;
        let (commit, run) = start(&f, &base, 2, &[("flake.nix", "{ }")]).await;
        let number = async |sql: &str| -> i64 {
            let row = f.state.db.query_one_raw(statement(sql, [])).await;
            row.unwrap().unwrap().try_get_by_index(0).unwrap()
        };
        let job = number("SELECT max(id) FROM sandbox_jobs").await;
        let project = rows::project_id(&*f.project().await);
        let dir = ProjectFiles::DebugSnapshots
            .dir(&f.state.data_dir, &project)
            .join(job.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("meta.json"), "{}").unwrap();
        let snapshot = "INSERT INTO ci_debug_snapshots
                 (job_id, project_id, commit_id, system, snapshot_dir, build_dirs_json, created_at, expires_at)
             VALUES (?, ?, ?, 'x86_64-linux', ?, '[\"/tmp/nix-build-secret-0\"]', 0, ?)";
        let values = [
            job.into(),
            project.as_str().into(),
            hex::encode(&commit).into(),
            dir.to_string_lossy().into_owned().into(),
            (now_millis() + 60_000).into(),
        ];
        f.state
            .db
            .execute_raw(statement(snapshot, values))
            .await
            .unwrap();
        f.state
            .db
            .execute_raw(statement("UPDATE sandbox_jobs SET status = 'failed'", []))
            .await
            .unwrap();
        let context = format!("ci/jobs/{job}/failure-context");
        let (_, before) = f.rest(&f.alice, "GET", &context, &[], None).await;
        assert_eq!(
            before["build_dirs"],
            json!(["/tmp/nix-build-secret-0"]),
            "{before}"
        );
        // The snapshot is of this job's commit alone.
        let set_commit = async |commit: &Bytes| {
            let set = "UPDATE sandbox_jobs SET commit_id = ?";
            let set = statement(set, [hex::encode(commit).into()]);
            f.state.db.execute_raw(set).await.unwrap();
        };
        set_commit(&base).await;
        let (_, wrong) = f.rest(&f.alice, "GET", &context, &[], None).await;
        assert_eq!(wrong["build_dirs"], json!([]), "{wrong}");
        set_commit(&commit).await;
        let tokens = format!("ci/jobs/{job}/debug-tokens");
        let minted = f
            .rest(&f.alice, "POST", &tokens, &[], Some(json!({})))
            .await;
        assert_eq!(minted.0, 201, "{}", minted.1);

        let uri = format!("scratch-runs/{run}");
        assert_eq!(
            f.rest_reply(&f.alice, "DELETE", &uri, &[], None)
                .await
                .status,
            204
        );
        assert!(!dir.exists());
        let job_row = format!("sandbox_jobs WHERE id = {job}");
        for table in ["ci_debug_snapshots", "ci_debug_tokens", &job_row] {
            assert_eq!(count(&f, table).await, 0, "{table}");
        }
        let (_, next) = start(&f, &base, 3, &[("flake.nix", "{ }")]).await;
        assert!(next > run);
        assert!(number("SELECT max(id) FROM sandbox_jobs").await > job);
    }

    #[tokio::test]
    async fn a_ban_ends_the_runs_and_bisects_of_a_maintainer() {
        let (f, base) = project().await;
        let (_, done) = start(&f, &base, 2, &[("flake.nix", "{ }")]).await;
        let sql = "UPDATE sandbox_jobs SET status = 'passed'";
        f.state.db.execute_raw(statement(sql, [])).await.unwrap();
        let (_, waiting) = start(&f, &base, 3, &[("flake.nix", "{ a = 1; }")]).await;
        let find = async |sql: &str| -> Option<i64> {
            let row = f.state.db.query_one_raw(statement(sql, [])).await.unwrap();
            row.map(|row| row.try_get_by_index(0).unwrap())
        };
        let sql = "UPDATE shelter_scratch_runs SET run_effects = 1";
        f.state.db.execute_raw(statement(sql, [])).await.unwrap();
        let sql = "INSERT INTO ci_bisect_runs
                     (project_id, created_by_user_id, good_commit, bad_commit, predicate_kind,
                      status, created_at)
                   SELECT project_id, user_id, commit_id, commit_id, 'check', 'queued', 0
                     FROM shelter_scratch_runs LIMIT 1";
        f.state.db.execute_raw(statement(sql, [])).await.unwrap();

        // The ban in the database counts at once, before the server ends the work.
        let sql = format!("SELECT job_id FROM shelter_scratch_runs WHERE id = {waiting}");
        let job = find(&sql).await.unwrap();
        let withheld = async || {
            let config = ci_effects::remote_dry_run_config(&f.state, job).await;
            config.unwrap().unwrap().only_mapped_secrets
        };
        assert!(!withheld().await);
        let set = async |banned: i64| {
            let sql = "UPDATE treat_auth_accounts SET banned = ? WHERE user_id = ?";
            let values = [banned.into(), f.alice.user.id.as_str().into()];
            f.state
                .db
                .execute_raw(statement(sql, values))
                .await
                .unwrap();
        };
        set(1).await;
        assert!(withheld().await);
        set(0).await;

        accounts::apply(&f.state, &f.dave.user, &f.alice.user.id, AccountChange::Ban)
            .await
            .unwrap();
        assert_eq!(count(&f, "shelter_scratch_runs").await, 1);
        let jobs = find("SELECT count(*) FROM sandbox_jobs WHERE kind = 'scratch'").await;
        assert_eq!(jobs, Some(1));
        let kept = find("SELECT id FROM shelter_scratch_runs").await;
        assert_eq!(kept, Some(done));
        let ended = find("SELECT count(*) FROM ci_bisect_runs WHERE status = 'cancelled'").await;
        assert_eq!(ended, Some(1));
    }

    #[tokio::test]
    async fn lists_have_no_output() {
        let (f, base) = project().await;
        let (_, run) = start(&f, &base, 2, &[("flake.nix", "{ }")]).await;
        let recorded = json!([{
            "timestamp": "2026-01-01T00:00:00Z", "host": "private.example", "method": "POST", "path": "/", "contentLength": 1
        }]);
        for sql in [
            format!("UPDATE shelter_scratch_runs SET recorded_requests_json = '{recorded}'"),
            "UPDATE sandbox_jobs SET log = 'private'".to_owned(),
        ] {
            f.state.db.execute_raw(statement(sql, [])).await.unwrap();
        }
        let project = rows::project_id(&*f.project().await);
        let user = &f.alice.user;
        let shown = get_scratch_run_inner(&f.state, &user.id, &project, f.path, run)
            .await
            .unwrap();
        assert_eq!(
            shown.recorded_requests.map(|requests| requests.len()),
            Some(1)
        );
        let (_, list) = f.rest(&f.alice, "GET", "scratch-runs", &[], None).await;
        let workbench = workbench(&f.state, user, f.path, run).await.unwrap();
        assert_eq!(workbench.history.len(), 1);
        let history = serde_json::to_string(&workbench.history).unwrap();
        for json in [list.to_string(), history] {
            assert!(
                json.contains("commitId") && !json.contains("private"),
                "{json}"
            );
        }
    }

    #[tokio::test]
    async fn a_run_starts_again_without_edits_or_with_several() {
        let (f, base) = project().await;
        let (commit, first) = start(&f, &base, 2, &[("flake.nix", "{ }")]).await;
        let rerun = async |run: i64, edits: Value| {
            let body = json!({ "edits": edits, "runEffects": null });
            let uri = format!("scratch-runs/{run}/rerun");
            let (status, run) = f.rest(&f.alice, "POST", &uri, &[], Some(body)).await;
            assert_eq!(status, 201, "{run}");
            run
        };
        let same = rerun(first, json!([])).await;
        assert_eq!(same["commitId"], hex::encode(&commit));
        let edits = json!([
            { "filePath": "a.txt", "content": "a\n" },
            { "filePath": "dir/b.txt", "content": "b\n" },
        ]);
        let edited = rerun(same["id"].as_i64().unwrap(), edits).await;
        let commit = Bytes::from(hex::decode(edited["commitId"].as_str().unwrap()).unwrap());
        for (name, content) in [("a.txt", "a\n"), ("dir/b.txt", "b\n"), ("flake.nix", "{ }")] {
            assert_eq!(exported(&f.state, &commit, name).await.unwrap(), content);
        }
    }

    #[tokio::test]
    async fn replaced_runs_do_not_block_other_changes() {
        let (f, base) = project().await;
        for version in 0..MAX_SCRATCH_RUNS_PER_USER_PROJECT + 2 {
            start(&f, &base, 2, &[("c.txt", &format!("{version}\n"))]).await;
        }
        assert_eq!(count(&f, "shelter_scratch_runs").await, MAX_HISTORY as i64);
        assert_eq!(count(&f, "shelter_hidden_refs").await, MAX_HISTORY as i64);
        for seed in 3..MAX_SCRATCH_RUNS_PER_USER_PROJECT as u8 + 2 {
            start(&f, &base, seed, &[("c.txt", "other\n")]).await;
        }
        let (status, refused) = f
            .rest(
                &f.alice,
                "POST",
                "scratch-runs",
                &[],
                Some(request(&base, 99, &[])),
            )
            .await;
        assert_eq!(
            (status.as_u16(), &refused["code"]),
            (409, &json!("scratch_quota_exceeded"))
        );
        // Another run of a change that has one still starts.
        start(&f, &base, 3, &[("c.txt", "again\n")]).await;
    }

    #[tokio::test]
    async fn refuses_unknown_commits_and_runs_that_no_runner_can_take() {
        let f = ProjectFixture::new("alice/scratch").await;
        let mut objects = Objects::new();
        let base = objects.commit_files(1, &[], "base", &[("a.txt", "a\n")]);
        f.push(objects, vec![update("main", None, Some(&base))])
            .await;
        let start = |body| f.rest(&f.alice, "POST", "scratch-runs", &[], Some(body));

        let (status, body) = start(request(&base, 1, &[])).await;
        assert_eq!((status.as_u16(), &body["code"]), (409, &json!("no_runner")));
        add_runner(&f, "aarch64-linux").await;
        let (status, body) = start(request(&base, 1, &[])).await;
        assert_eq!(
            (status.as_u16(), &body["targetSystem"]),
            (201, &json!("aarch64-linux"))
        );

        // Never uploaded, uploaded without naming its pack, and without its parent.
        let unknown = Bytes::from(vec![0x11; 20]);
        let (_, body) = start(request(&unknown, 2, &[])).await;
        assert_eq!(body["code"], "unknown_commit");
        let mut parent = Objects::new();
        let missing = parent.commit_files(3, &[&base], "parent", &[("a.txt", "b\n")]);
        let mut objects = Objects::new();
        let commit = objects.commit_files(4, &[&missing], "child", &[("a.txt", "c\n")]);
        let pack = f.upload(objects).await;
        let (_, body) = start(request(&commit, 4, &[])).await;
        assert_eq!(body["code"], "unknown_commit");
        let (_, body) = start(request(&commit, 4, &[&pack])).await;
        assert_eq!(body["code"], "missing_object", "{body}");
        assert_eq!(count(&f, "shelter_scratch_runs").await, 1);
    }

    #[tokio::test]
    async fn a_dry_run_needs_a_runner_that_may_have_secrets() {
        let f = ProjectFixture::new("alice/scratch").await;
        let mut objects = Objects::new();
        let base = objects.commit_files(1, &[], "base", &[("a.txt", "a\n")]);
        f.push(objects, vec![update("main", None, Some(&base))])
            .await;
        let systems = ["aarch64-linux".to_owned()];
        let db = &f.state.db;
        let user = f.dave.user.id.as_str();
        let shared = ci_runners::create_runner(db, None, "shared", &systems, &[], 1, user)
            .await
            .unwrap();
        let start = async |run_effects: bool| {
            let mut body = request(&base, 1, &[]);
            body["run_effects"] = run_effects.into();
            f.rest(&f.alice, "POST", "scratch-runs", &[], Some(body))
                .await
        };

        let (status, body) = start(true).await;
        assert_eq!((status.as_u16(), &body["code"]), (409, &json!("no_runner")));
        assert!(body.to_string().contains("may run effects"), "{body}");
        assert_eq!(count(&f, "shelter_scratch_runs").await, 0);
        assert_eq!(start(false).await.0.as_u16(), 201);
        ci_runners::set_runner_effects_trust(db, &shared.runner.id, true)
            .await
            .unwrap();
        let (status, body) = start(true).await;
        assert_eq!(
            (status.as_u16(), &body["targetSystem"]),
            (201, &json!("aarch64-linux"))
        );
    }

    #[tokio::test]
    async fn the_event_stream_ends_with_the_result() {
        use futures::StreamExt as _;

        let (f, base) = project().await;
        let (_, run) = start(&f, &base, 2, &[("c.txt", "1\n")]).await;
        assert!(follow(&f.state, &f.bob.user, f.path, run).await.is_err());
        let events = follow(&f.state, &f.alice.user, f.path, run).await.unwrap();
        let mut events = std::pin::pin!(events);
        let first = events.next().await.unwrap();
        assert_eq!(first.snapshot.unwrap().status, CheckStatus::Queued);
        let failed = "UPDATE sandbox_jobs SET status = 'failed', log = 'boom'";
        f.state.db.execute_raw(statement(failed, [])).await.unwrap();
        let last = events.next().await.unwrap().snapshot.unwrap();
        assert_eq!(
            (last.status, last.log.as_str()),
            (CheckStatus::Failed, "boom")
        );
        assert!(events.next().await.is_none());
    }
}
