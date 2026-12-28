//! When the inputs of a project are updated: the schedule that its maintainers save, the background
//! task that follows it, and how the last run ended.

use std::time::Duration;

use jj_lib::repo_path::RepoPathBuf;
use sea_orm::sea_query::StringLen;
use sea_orm::{
    ConnectionTrait as _, DatabaseConnection, DbErr, DeriveActiveEnum, EntityTrait as _, EnumIter,
    FromQueryResult,
};
use treat::extract::Extract;

use super::github::{GitHub, UpstreamResolver};
use super::inputs::TACK_LOCK;
use super::run::{RUNS_ALREADY, execute_lock_update, open_proposal, truncated};
use crate::AppState;
use crate::server::access;
use crate::server::auth::{self, SignedIn};
use crate::server::entities::{project, user};
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects;
use crate::server::query::statement;
use crate::server::repo::files::PathRead;
use crate::server::storage::now_millis;
use crate::server::typeid::{ProjectId, UserId};

/// How often the background task checks for due schedules.
const SCHEDULER_POLL: Duration = Duration::from_secs(300);

/// When a schedule tries again after a run that could not check every input.
pub(super) const RETRY: i64 = DAY_MS;

const DAY_MS: i64 = 86_400_000;

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
pub enum LockUpdateCadence {
    Daily,
    #[default]
    Weekly,
    Monthly,
}

impl LockUpdateCadence {
    /// The time of a run after one at `now`.
    fn after(self, now: i64) -> i64 {
        now + DAY_MS
            * match self {
                Self::Daily => 1,
                Self::Weekly => 7,
                Self::Monthly => 30,
            }
    }
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
pub enum LockUpdateTarget {
    #[default]
    Auto,
    Tack,
    Flake,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockUpdateStatus {
    pub has_flake_lock: bool,
    pub has_tack_lock: bool,
    pub can_maintain: bool,
    pub web_commits_allowed: bool,
    pub enabled: bool,
    pub cadence: LockUpdateCadence,
    pub target: LockUpdateTarget,
    pub filter_inputs: String,
    pub auto_merge: bool,
    pub open_proposal_number: Option<i32>,
    pub last_run_at: Option<i64>,
    pub next_run_at: Option<i64>,
    pub last_status: Option<String>,
    pub last_message: Option<String>,
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct SaveLockUpdateSchedule {
    pub path: String,
    pub enabled: bool,
    pub cadence: LockUpdateCadence,
    pub target: LockUpdateTarget,
    pub filter_inputs: String,
    pub auto_merge: bool,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdatedInputSummary {
    pub name: String,
    pub old_rev: String,
    pub new_rev: String,
    pub source: String,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockUpdateRunResult {
    pub lock_file: String,
    pub updated: Vec<UpdatedInputSummary>,
    /// Inputs that stay as they are on purpose, each with the reason.
    pub skipped: Vec<String>,
    /// Inputs whose newest commit could not be found or read, each with the reason.
    pub failed: Vec<String>,
    pub proposal_number: Option<i32>,
    pub reused_proposal: bool,
    pub message: String,
}

#[derive(Clone, Debug, Default, FromQueryResult)]
pub(super) struct Schedule {
    pub enabled: bool,
    pub cadence: LockUpdateCadence,
    pub target: LockUpdateTarget,
    pub filter_inputs: String,
    pub auto_merge: bool,
    /// The maintainer who saved it, for whom it runs.
    pub actor_user_id: Option<UserId>,
    /// The proposal of the last update.
    pub proposal_number: Option<i32>,
    pub last_run_at: Option<i64>,
    pub next_run_at: Option<i64>,
    pub last_status: Option<String>,
    pub last_message: Option<String>,
}

pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    for sql in [
        "CREATE TABLE IF NOT EXISTS lock_update_schedules (
             project_id TEXT PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
             enabled INTEGER NOT NULL DEFAULT 0,
             cadence TEXT NOT NULL DEFAULT 'weekly',
             target TEXT NOT NULL DEFAULT 'auto',
             filter_inputs TEXT NOT NULL DEFAULT '',
             auto_merge INTEGER NOT NULL DEFAULT 0,
             actor_user_id TEXT REFERENCES users (id) ON DELETE SET NULL,
             proposal_number INTEGER,
             last_run_at INTEGER,
             next_run_at INTEGER,
             last_status TEXT,
             last_message TEXT
         ) WITHOUT ROWID",
        // The commits that the updater wrote.
        "CREATE TABLE IF NOT EXISTS lock_update_commits (
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             commit_id TEXT NOT NULL,
             PRIMARY KEY (project_id, commit_id)
         ) WITHOUT ROWID",
        // The proposals whose text shows the impact of their commits.
        "CREATE TABLE IF NOT EXISTS lock_update_proposals (
             proposal_id TEXT PRIMARY KEY REFERENCES proposals (id) ON DELETE CASCADE
         ) WITHOUT ROWID",
    ] {
        db.execute_raw(statement(sql, [])).await?;
    }
    Ok(())
}

/// Spawns the periodic background task that runs due lockfile update schedules.
pub fn spawn_scheduler(state: AppState) {
    state.background.clone().every(SCHEDULER_POLL, move || {
        let state = state.clone();
        async move {
            let github = GitHub::new(&state.data_dir);
            if let Err(err) = run_due_schedules(&state, now_millis(), &github).await {
                tracing::warn!("scheduled lockfile updates failed: {err}");
            }
        }
    });
}

/// Runs each enabled schedule whose time has come at `now`.
pub(super) async fn run_due_schedules(
    state: &AppState,
    now: i64,
    resolver: &dyn UpstreamResolver,
) -> ApiResult<()> {
    let sql = "SELECT project_id FROM lock_update_schedules WHERE enabled = 1 AND next_run_at <= ?";
    for row in (state.db)
        .query_all_raw(statement(sql, [now.into()]))
        .await?
    {
        let id: ProjectId = row.try_get_by_index(0)?;
        // An error of one project doesn't keep the others waiting.
        if let Err(err) = run_schedule(state, &id, now, resolver).await {
            tracing::warn!(project = %id, "a scheduled lockfile update failed: {err}");
        }
    }
    Ok(())
}

async fn run_schedule(
    state: &AppState,
    id: &ProjectId,
    now: i64,
    resolver: &dyn UpstreamResolver,
) -> ApiResult<()> {
    let db = &state.db;
    let schedule = read_schedule(db, id).await?;
    // First, so that a run that is slow or fails isn't started again at each poll.
    let next = schedule.cadence.after(now);
    db.execute_raw(statement(
        "UPDATE lock_update_schedules SET next_run_at = ? WHERE project_id = ?",
        [next.into(), id.as_str().into()],
    ))
    .await?;
    let actor = match maintainer(state, id, &schedule).await {
        Ok(actor) => actor,
        Err(problem) => {
            record_outcome(db, id, now, "error", problem, None).await;
            return Ok(());
        }
    };
    let Some(project) = project::Entity::find_by_id(id.clone()).one(db).await? else {
        return Ok(());
    };
    let (target, filter) = (schedule.target, &schedule.filter_inputs);
    match execute_lock_update(state, &actor.id, &project, target, filter, resolver).await {
        Ok(result) => {
            tracing::info!(
                project = project.path,
                updated = result.updated.len(),
                failed = result.failed.len(),
                proposal = ?result.proposal_number,
                "scheduled lockfile update finished"
            );
            if result.failed.is_empty() {
                return Ok(());
            }
        }
        // That run records how it ends.
        Err(err) if err.code == RUNS_ALREADY => {}
        Err(err) => {
            tracing::warn!(project = project.path, error = %err, "scheduled lockfile update failed");
            let message = truncated(&err.to_string(), 300);
            record_outcome(db, id, now, "error", &message, None).await;
        }
    }
    // A month is long to wait for the end of an outage.
    db.execute_raw(statement(
        "UPDATE lock_update_schedules SET next_run_at = min(next_run_at, ?)
         WHERE project_id = ? AND enabled = 1",
        [(now + RETRY).into(), id.as_str().into()],
    ))
    .await?;
    Ok(())
}

/// Who `schedule` runs for, or why it can't.
async fn maintainer(
    state: &AppState,
    project: &ProjectId,
    schedule: &Schedule,
) -> Result<user::Model, &'static str> {
    let actor = (schedule.actor_user_id.as_ref())
        .ok_or("Schedule has no active maintainer account configured.")?;
    let actor = auth::active_user(state, actor).await;
    let actor = actor.map_err(|_| "Scheduled maintainer account is no longer active.")?;
    match projects::can_maintain(&state.db, project, &actor).await {
        Ok(true) => Ok(actor),
        _ => Err("Configured user is no longer a project maintainer."),
    }
}

/// The schedule of a project; the default one if nobody saved any.
pub(super) async fn read_schedule(
    db: &DatabaseConnection,
    project: &ProjectId,
) -> Result<Schedule, DbErr> {
    let sql = "SELECT * FROM lock_update_schedules WHERE project_id = ?";
    let schedule = Schedule::find_by_statement(statement(sql, [project.as_str().into()]));
    Ok(schedule.one(db).await?.unwrap_or_default())
}

/// Records how a run ended, and its `proposal` if it has one.
pub(super) async fn record_outcome(
    db: &DatabaseConnection,
    project: &ProjectId,
    now: i64,
    status: &str,
    message: &str,
    proposal: Option<i32>,
) {
    let recorded = db.execute_raw(statement(
        "INSERT INTO lock_update_schedules
             (project_id, last_run_at, last_status, last_message, proposal_number)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (project_id) DO UPDATE SET
             last_run_at = excluded.last_run_at,
             last_status = excluded.last_status,
             last_message = excluded.last_message,
             proposal_number = COALESCE(excluded.proposal_number, proposal_number)",
        [
            project.as_str().into(),
            now.into(),
            status.into(),
            message.into(),
            proposal.into(),
        ],
    ));
    if let Err(err) = recorded.await {
        tracing::warn!(%project, "cannot record how a lockfile update ended: {err}");
    }
}

async fn status_of(
    state: &AppState,
    viewer: &user::Model,
    project: &project::Model,
) -> ApiResult<LockUpdateStatus> {
    let path = projects::storage_path(project).map_err(ApiError::internal)?;
    let snapshot = state.registry.snapshot(&path).await?;
    // A project without a commit has no trunk.
    let trunk = snapshot.resolve("trunk()").await.ok();
    let has_file = async |name: &str| -> ApiResult<bool> {
        let Some(commit) = &trunk else {
            return Ok(false);
        };
        let file = RepoPathBuf::from_internal_string(name).map_err(ApiError::internal)?;
        let read = snapshot.read_path(commit, &file, Some(0)).await?;
        Ok(matches!(read, PathRead::File(_)))
    };
    let schedule = read_schedule(&state.db, &project.id).await?;
    let open = open_proposal(state, project, schedule.proposal_number).await?;
    Ok(LockUpdateStatus {
        has_flake_lock: has_file("flake.lock").await?,
        has_tack_lock: has_file(TACK_LOCK).await?,
        can_maintain: projects::can_maintain(&state.db, &project.id, viewer).await?,
        web_commits_allowed: (projects::merge_rules(&state.db, project).await?).web_commits(),
        enabled: schedule.enabled,
        cadence: schedule.cadence,
        target: schedule.target,
        filter_inputs: schedule.filter_inputs,
        auto_merge: schedule.auto_merge,
        open_proposal_number: open.map(|(number, _)| number),
        last_run_at: schedule.last_run_at,
        next_run_at: schedule.next_run_at.filter(|_| schedule.enabled),
        last_status: schedule.last_status,
        last_message: schedule.last_message,
    })
}

/// Reads the lockfile auto-update schedule and latest run status for a project.
#[treat::rpc(browser)]
pub async fn lock_update_status(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<LockUpdateStatus> {
    let user = &viewer.user().id;
    let path = access::project_path(state, user, &path).await?;
    let project = access::readable(&state.db, user, path.as_str()).await?;
    status_of(state, viewer.user(), &project).await
}

/// Saves the per-project lockfile auto-update schedule (maintainers only).
#[treat::rpc(browser)]
pub async fn save_lock_update_schedule(
    state: &AppState,
    viewer: Extract<SignedIn>,
    input: SaveLockUpdateSchedule,
) -> ApiResult<LockUpdateStatus> {
    let refusal = "Only project maintainers can configure lockfile update schedules.";
    let project = access::maintained(state, viewer.user(), &input.path, refusal).await?;
    let next_run_at = (input.enabled).then(|| input.cadence.after(now_millis()));
    state
        .db
        .execute_raw(statement(
            "INSERT INTO lock_update_schedules
                 (project_id, enabled, cadence, target, filter_inputs, auto_merge, actor_user_id, next_run_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(project_id) DO UPDATE SET
                 enabled = excluded.enabled,
                 cadence = excluded.cadence,
                 target = excluded.target,
                 filter_inputs = excluded.filter_inputs,
                 auto_merge = excluded.auto_merge,
                 actor_user_id = excluded.actor_user_id,
                 next_run_at = excluded.next_run_at",
            [
                project.id.as_str().into(),
                input.enabled.into(),
                input.cadence.into(),
                input.target.into(),
                normalize_filter(&input.filter_inputs).into(),
                input.auto_merge.into(),
                viewer.user().id.as_str().into(),
                next_run_at.into(),
            ],
        ))
        .await?;
    status_of(state, viewer.user(), &project).await
}

/// Checks upstream revisions right now and opens (or updates) a lockfile update proposal
/// (maintainers only).
#[treat::rpc(browser)]
pub async fn trigger_lock_update(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    target: Option<LockUpdateTarget>,
    filter_inputs: Option<String>,
) -> ApiResult<LockUpdateRunResult> {
    let refusal = "Only project maintainers can trigger lockfile updates.";
    let project = access::maintained(state, viewer.user(), &path, refusal).await?;
    let schedule = read_schedule(&state.db, &project.id).await?;
    let target = target.unwrap_or(schedule.target);
    let filter = filter_inputs.map_or(schedule.filter_inputs, |raw| normalize_filter(&raw));
    let github = GitHub::new(&state.data_dir);
    let actor = &viewer.user().id;
    execute_lock_update(state, actor, &project, target, &filter, &github).await
}

fn normalize_filter(raw: &str) -> String {
    let names = raw.split([',', '\n', ' ']).map(str::trim);
    let names: Vec<&str> = names.filter(|name| !name.is_empty()).take(64).collect();
    names.join(", ")
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{NewCommits, push, push_tack, row, tack_lock};
    use super::super::run::Running;
    use super::*;
    use crate::tests::create_project;
    use crate::tests::fixture::ProjectFixture;

    #[tokio::test]
    async fn scheduled_and_manual_lock_updates_open_then_reuse_proposal() {
        let f = ProjectFixture::new("alice/monorepo").await;
        // Also create a second Shelter project referenced by Tack.
        create_project(&f.app, "alice/lib").await;
        crate::tests::set_owner(&f.state, "alice/lib", &f.alice).await;
        let lib_c1 = push(
            &f,
            "alice/lib",
            (1, None),
            &[("default.nix", "{ v = 1; }\n")],
            "main",
        )
        .await;
        push(
            &f,
            "alice/lib",
            (2, Some(&lib_c1)),
            &[("default.nix", "{ v = 2; }\n")],
            "main",
        )
        .await;

        let origin = f.state.auth_runtime.origin.trim_end_matches('/');
        let pins_toml = format!(
            "[shorturls]\nshelter = \"git+{origin}/{{path}}.git\"\n\n\
             [inputs.lib]\nurl = \"shelter:alice/lib\"\ngroup = \"internal\"\n\n\
             [inputs.nixpkgs]\nurl = \"github:NixOS/nixpkgs/nixpkgs-unstable\"\ngroup = \"core\"\n"
        );
        let pins_lock = format!(
            r#"{{
  "$declared": {{
    "lib": "shelter:alice/lib",
    "nixpkgs": "github:NixOS/nixpkgs/nixpkgs-unstable"
  }},
  "lib": {{
    "type": "git",
    "url": "{origin}/alice/lib.git",
    "ref": "refs/heads/main",
    "rev": "{}",
    "narHash": "sha256-0000000000000000000000000000000000000000000=",
    "lastModified": 1700000000
  }},
  "nixpkgs": {{
    "type": "github",
    "owner": "NixOS",
    "repo": "nixpkgs",
    "rev": "1111111111111111111111111111111111111111",
    "narHash": "sha256-1111111111111111111111111111111111111111111=",
    "lastModified": 1700000000
  }}
}}"#,
            hex::encode(lib_c1)
        );
        push_tack(&f, (1, None), &pins_toml, &pins_lock).await;

        let project = row(&f, "alice/monorepo").await;
        let first = execute_lock_update(
            &f.state,
            &f.alice.id,
            &project,
            LockUpdateTarget::Auto,
            "",
            &NewCommits::new("a"),
        )
        .await
        .unwrap();
        assert_eq!(first.lock_file, ".tack/pins.lock.json");
        assert_eq!(
            first.updated.len(),
            2,
            "both shelter:alice/lib and nixpkgs should update"
        );
        let prop_num = first.proposal_number.expect("should open proposal");
        assert!(!first.reused_proposal);

        // Now schedule a due run with an even newer nixpkgs rev and verify it updates the SAME
        // open proposal in place instead of opening a duplicate.
        let now = now_millis();
        f.state
            .db
            .execute_raw(statement(
                "UPDATE lock_update_schedules
                 SET enabled = 1, cadence = 'daily', target = 'tack',
                     actor_user_id = ?, next_run_at = ?
                 WHERE project_id = ?",
                [
                    f.alice.id.as_str().into(),
                    (now - 1000).into(),
                    project.id.as_str().into(),
                ],
            ))
            .await
            .unwrap();

        run_due_schedules(&f.state, now, &NewCommits::new("b"))
            .await
            .unwrap();

        let sched = read_schedule(&f.state.db, &project.id).await.unwrap();
        assert_eq!(sched.proposal_number, Some(prop_num));
        assert_eq!(sched.last_status.as_deref(), Some("updated"));
        assert!(sched.next_run_at.unwrap() > now);
    }

    #[tokio::test]
    async fn an_error_of_one_project_leaves_the_schedules_of_the_others() {
        let f = ProjectFixture::new("alice/one").await;
        create_project(&f.app, "alice/two").await;
        let db = &f.state.db;
        let mut ids = [row(&f, "alice/one").await.id, row(&f, "alice/two").await.id];
        // The order of the table.
        ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        let [broken, other] = ids;
        let now = now_millis();
        for id in [&broken, &other] {
            let sql = "INSERT INTO lock_update_schedules (project_id, enabled, next_run_at) VALUES (?, 1, ?)";
            let schedule = statement(sql, [id.as_str().into(), (now - 1).into()]);
            db.execute_raw(schedule).await.unwrap();
        }
        let sql = format!(
            "CREATE TRIGGER broken_schedule BEFORE UPDATE ON lock_update_schedules
             WHEN OLD.project_id = '{broken}' BEGIN SELECT RAISE(ABORT, 'disk full'); END"
        );
        db.execute_unprepared(&sql).await.unwrap();
        let github = NewCommits::new("2");
        run_due_schedules(&f.state, now, &github).await.unwrap();
        let ended = async |id| read_schedule(db, id).await.unwrap().last_status;
        assert_eq!(ended(&broken).await, None);
        assert_eq!(ended(&other).await.as_deref(), Some("error"));
    }

    #[tokio::test]
    async fn a_failed_lookup_is_an_error_and_tried_again_soon() {
        let f = ProjectFixture::new("alice/outage").await;
        let toml = "[inputs.gone]\nurl = \"github:o/gone\"\n";
        let lock = tack_lock(&[("gone", serde_json::json!({}))]);
        push_tack(&f, (1, None), toml, &lock).await;
        let project = row(&f, "alice/outage").await;
        let now = now_millis();
        let sql = "INSERT INTO lock_update_schedules (project_id, enabled, cadence, actor_user_id, next_run_at)
             VALUES (?, 1, 'monthly', ?, ?)";
        let values = [
            project.id.as_str().into(),
            f.alice.id.as_str().into(),
            (now - 1).into(),
        ];
        f.state
            .db
            .execute_raw(statement(sql, values))
            .await
            .unwrap();
        let github = NewCommits::new("2");
        run_due_schedules(&f.state, now, &github).await.unwrap();
        let schedule = read_schedule(&f.state.db, &project.id).await.unwrap();
        assert_eq!(schedule.last_status.as_deref(), Some("error"));
        let message = schedule.last_message.unwrap();
        assert!(
            message.contains("gone (GitHub API returned 502"),
            "{message}"
        );
        assert_eq!(schedule.next_run_at, Some(now + RETRY));

        let running = Running::start(&project.id).unwrap();
        let target = LockUpdateTarget::Tack;
        let run = || execute_lock_update(&f.state, &f.alice.id, &project, target, "", &github);
        assert_eq!(run().await.unwrap_err().code, RUNS_ALREADY);
        drop(running);
        let done = run().await.unwrap();
        assert_eq!((done.updated.len(), done.failed.len()), (0, 1));
    }
}
