//! Remote CI runner registry, enrollment tokens, DB schema, browser RPCs, and CLI management.
//!
//! Runners may be enrolled at two scopes:
//! - **Instance-wide** (`scope_project_id IS NULL`): created by server admins; eligible for jobs
//!   from any project on the server.
//! - **Project-scoped** (`scope_project_id = <project_id>`): created by a project maintainer;
//!   strictly restricted to jobs belonging to that single project.
//!
//! Raw runner tokens (`shlr_<64 hex>`) are returned once at creation and stored solely as SHA-256
//! hex digests.

use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::Context as _;
use clap::{Args, Subcommand};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult};
use sha2::Digest as _;
use shelter_proto::runner::{
    LEASE_TOKEN_PREFIX, RUNNER_TOKEN_PREFIX, normalize_labels, normalize_systems,
    validate_runner_name,
};
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci_automation::local_system;
use crate::server::ci_effects::NO_EFFECT_RUNS;
use crate::server::db;
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects::read_project_header;
use crate::server::query::statement;
use crate::server::storage::{Storage, now_millis};
use crate::server::typeid::{CiRunnerId, ProjectId, UserId};

/// A runner whose last poll/heartbeat was within this window is considered online.
const ONLINE_WINDOW_MS: i64 = 90_000;

/// Adds typed columns to `table` when missing (non-destructive SQLite migration).
async fn add_missing_typed_columns(
    db: &DatabaseConnection,
    table: &str,
    columns: &[(&str, &str)],
) -> Result<(), DbErr> {
    #[derive(FromQueryResult)]
    struct Col {
        name: String,
    }
    let present = Col::find_by_statement(statement(
        "SELECT name FROM pragma_table_info(?)",
        [table.into()],
    ))
    .all(db)
    .await?;
    for &(name, ddl) in columns {
        if !present.iter().any(|c| c.name == name) {
            db.execute_raw(statement(
                &format!("ALTER TABLE {table} ADD COLUMN {name} {ddl}"),
                [],
            ))
            .await?;
        }
    }
    Ok(())
}

pub(crate) async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS ci_runners (
             id TEXT PRIMARY KEY,
             name TEXT NOT NULL,
             scope_project_id TEXT REFERENCES projects (id) ON DELETE CASCADE,
             token_hash TEXT NOT NULL UNIQUE,
             systems TEXT NOT NULL DEFAULT '[]',
             labels TEXT NOT NULL DEFAULT '[]',
             concurrency INTEGER NOT NULL DEFAULT 1,
             image_id TEXT,
             version TEXT,
             enabled INTEGER NOT NULL DEFAULT 1,
             trusted_for_effects INTEGER NOT NULL DEFAULT 0,
             active_jobs INTEGER NOT NULL DEFAULT 0,
             last_seen_at INTEGER,
             created_by TEXT NOT NULL,
             created_at INTEGER NOT NULL
         )",
        [],
    ))
    .await?;
    add_missing_typed_columns(
        db,
        "ci_runners",
        &[("trusted_for_effects", "INTEGER NOT NULL DEFAULT 0")],
    )
    .await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS ci_runners_scope ON ci_runners (scope_project_id, enabled)",
        [],
    ))
    .await?;
    Ok(())
}

/// SHA-256 hex digest of a bearer token (`shlr_...` or `shlj_...`).
pub(crate) fn hash_token(token: &str) -> String {
    hex::encode(sha2::Sha256::digest(token.as_bytes()))
}

fn mint_prefixed_token(prefix: &str) -> anyhow::Result<String> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).context("generate random runner token")?;
    Ok(format!("{prefix}{}", hex::encode(bytes)))
}

pub(crate) fn mint_runner_token() -> anyhow::Result<String> {
    mint_prefixed_token(RUNNER_TOKEN_PREFIX)
}

pub(crate) fn mint_lease_token() -> anyhow::Result<String> {
    mint_prefixed_token(LEASE_TOKEN_PREFIX)
}

#[derive(Clone, Debug, FromQueryResult)]
pub(crate) struct RunnerRow {
    pub id: String,
    pub name: String,
    pub scope_project_id: Option<String>,
    pub systems: String,
    pub labels: String,
    pub concurrency: i64,
    pub image_id: Option<String>,
    pub version: Option<String>,
    pub enabled: i64,
    pub trusted_for_effects: i64,
    pub active_jobs: i64,
    pub last_seen_at: Option<i64>,
    pub created_at: i64,
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct CiRunnerSummary {
    pub id: String,
    pub name: String,
    /// `None` for instance-wide runners; project ID for project-scoped runners.
    pub scope_project_id: Option<String>,
    pub systems: Vec<String>,
    pub labels: Vec<String>,
    pub concurrency: i64,
    pub image_id: Option<String>,
    pub version: Option<String>,
    pub enabled: bool,
    /// Whether this runner may run effects and fetch private flake inputs, which takes secrets. A
    /// project's own runner always may; for others an admin decides.
    pub trusted_for_effects: bool,
    pub online: bool,
    pub active_jobs: i64,
    pub last_seen_at: Option<i64>,
    pub created_at: i64,
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct CreatedCiRunner {
    /// One-time enrollment token (`shlr_...`). Never returned again.
    #[form(sensitive)]
    pub token: String,
    pub runner: CiRunnerSummary,
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct RunnerListResponse {
    pub origin: String,
    pub local_runner_enabled: bool,
    pub runners: Vec<CiRunnerSummary>,
}

impl RunnerRow {
    pub(crate) fn parsed_systems(&self) -> Vec<String> {
        serde_json::from_str(&self.systems).unwrap_or_default()
    }

    pub(crate) fn parsed_labels(&self) -> Vec<String> {
        serde_json::from_str(&self.labels).unwrap_or_default()
    }

    pub(crate) fn into_summary(self, now_ms: i64) -> CiRunnerSummary {
        let online = self
            .last_seen_at
            .is_some_and(|seen| now_ms.saturating_sub(seen) <= ONLINE_WINDOW_MS);
        let systems = self.parsed_systems();
        let labels = self.parsed_labels();
        let trusted_for_effects = self.trusted_for_effects != 0 || self.scope_project_id.is_some();
        CiRunnerSummary {
            id: self.id,
            name: self.name,
            scope_project_id: self.scope_project_id,
            systems,
            labels,
            concurrency: self.concurrency,
            image_id: self.image_id,
            version: self.version,
            enabled: self.enabled != 0,
            trusted_for_effects,
            online,
            active_jobs: self.active_jobs,
            last_seen_at: self.last_seen_at,
            created_at: self.created_at,
        }
    }
}

pub(crate) async fn find_by_token(
    db: &DatabaseConnection,
    raw_token: &str,
) -> Result<Option<RunnerRow>, DbErr> {
    if !raw_token.starts_with(RUNNER_TOKEN_PREFIX) {
        return Ok(None);
    }
    let digest = hash_token(raw_token);
    RunnerRow::find_by_statement(statement(
        "SELECT id, name, scope_project_id, systems, labels, concurrency, image_id, version,
                enabled, trusted_for_effects, active_jobs, last_seen_at, created_at
         FROM ci_runners WHERE token_hash = ?",
        [digest.into()],
    ))
    .one(db)
    .await
}

pub(crate) async fn create_runner(
    db: &DatabaseConnection,
    scope_project_id: Option<&ProjectId>,
    name: &str,
    systems: &[String],
    labels: &[String],
    concurrency: i64,
    created_by: &str,
) -> ApiResult<CreatedCiRunner> {
    let name = validate_runner_name(name).map_err(|msg| ApiError::bad_request("bad_name", msg))?;
    let mut systems =
        normalize_systems(systems).map_err(|msg| ApiError::bad_request("bad_system", msg))?;
    if systems.is_empty() {
        systems.push(local_system().to_owned());
    }
    let labels = normalize_labels(labels).map_err(|msg| ApiError::bad_request("bad_label", msg))?;
    let concurrency = concurrency.clamp(1, 64);

    let id = CiRunnerId::new();
    let token = mint_runner_token().map_err(ApiError::from)?;
    let token_hash = hash_token(&token);
    let systems_json = serde_json::to_string(&systems).map_err(anyhow::Error::from)?;
    let labels_json = serde_json::to_string(&labels).map_err(anyhow::Error::from)?;
    let now = now_millis();

    db.execute_raw(statement(
        "INSERT INTO ci_runners
             (id, name, scope_project_id, token_hash, systems, labels, concurrency,
              enabled, active_jobs, created_by, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, 1, 0, ?, ?)",
        [
            id.as_str().into(),
            name.clone().into(),
            scope_project_id.map(|p| p.as_str().to_owned()).into(),
            token_hash.into(),
            systems_json.into(),
            labels_json.into(),
            concurrency.into(),
            created_by.into(),
            now.into(),
        ],
    ))
    .await?;

    Ok(CreatedCiRunner {
        token,
        runner: CiRunnerSummary {
            id: id.into_string(),
            name,
            scope_project_id: scope_project_id.map(|p| p.as_str().to_owned()),
            systems,
            labels,
            concurrency,
            image_id: None,
            version: None,
            enabled: true,
            trusted_for_effects: scope_project_id.is_some(),
            online: false,
            active_jobs: 0,
            last_seen_at: None,
            created_at: now,
        },
    })
}

pub(crate) async fn list_runners(
    db: &DatabaseConnection,
    scope_project_id: Option<&ProjectId>,
) -> Result<Vec<CiRunnerSummary>, DbErr> {
    let rows = match scope_project_id {
        None => RunnerRow::find_by_statement(statement(
            "SELECT id, name, scope_project_id, systems, labels, concurrency, image_id, version,
                        enabled, trusted_for_effects, active_jobs, last_seen_at, created_at
                 FROM ci_runners WHERE scope_project_id IS NULL
                 ORDER BY created_at DESC, id DESC",
            [],
        ))
        .all(db)
        .await?,
        Some(project) => RunnerRow::find_by_statement(statement(
            "SELECT id, name, scope_project_id, systems, labels, concurrency, image_id, version,
                        enabled, trusted_for_effects, active_jobs, last_seen_at, created_at
                 FROM ci_runners WHERE scope_project_id = ?
                 ORDER BY created_at DESC, id DESC",
            [project.as_str().into()],
        ))
        .all(db)
        .await?,
    };
    let now = now_millis();
    Ok(rows.into_iter().map(|r| r.into_summary(now)).collect())
}

pub(crate) async fn set_runner_enabled(
    db: &DatabaseConnection,
    id: &str,
    scope_project_id: Option<&ProjectId>,
    enabled: bool,
) -> Result<bool, DbErr> {
    let res = match scope_project_id {
        None => {
            db.execute_raw(statement(
                "UPDATE ci_runners SET enabled = ? WHERE id = ? AND scope_project_id IS NULL",
                [i64::from(enabled).into(), id.into()],
            ))
            .await?
        }
        Some(project) => {
            db.execute_raw(statement(
                "UPDATE ci_runners SET enabled = ? WHERE id = ? AND scope_project_id = ?",
                [
                    i64::from(enabled).into(),
                    id.into(),
                    project.as_str().into(),
                ],
            ))
            .await?
        }
    };
    Ok(res.rows_affected() > 0)
}

/// Says whether an instance-wide runner may have secrets. A project's own runner always may.
pub(crate) async fn set_runner_effects_trust(
    db: &DatabaseConnection,
    id: &str,
    trusted: bool,
) -> Result<bool, DbErr> {
    let changed = db
        .execute_raw(statement(
            "UPDATE ci_runners SET trusted_for_effects = ? WHERE id = ? AND scope_project_id IS NULL",
            [trusted.into(), id.into()],
        ))
        .await?;
    Ok(changed.rows_affected() > 0)
}

pub(crate) async fn delete_runner(
    db: &DatabaseConnection,
    id: &str,
    scope_project_id: Option<&ProjectId>,
) -> Result<bool, DbErr> {
    let res = match scope_project_id {
        None => {
            db.execute_raw(statement(
                "DELETE FROM ci_runners WHERE id = ? AND scope_project_id IS NULL",
                [id.into()],
            ))
            .await?
        }
        Some(project) => {
            db.execute_raw(statement(
                "DELETE FROM ci_runners WHERE id = ? AND scope_project_id = ?",
                [id.into(), project.as_str().into()],
            ))
            .await?
        }
    };
    Ok(res.rows_affected() > 0)
}

/// Whether the runner `r` may have a project's secrets: an admin said so, or it is the project's own and
/// takes no jobs of others.
pub(crate) const TRUSTED: &str = "(r.trusted_for_effects = 1 OR r.scope_project_id IS NOT NULL)";

/// The condition that the runner `r` takes jobs of the project that the SQL expression `project` names.
fn serves(project: &str) -> String {
    format!("r.enabled = 1 AND {}", may_serve(project))
}

/// Like [`serves`], also for a paused runner. Fetching the project's private flake inputs takes a
/// secret, so all its jobs need a trusted runner.
fn may_serve(project: &str) -> String {
    format!(
        "(r.scope_project_id IS NULL OR r.scope_project_id = {project})
         AND ({TRUSTED} OR NOT EXISTS (
             SELECT 1 FROM project_secrets s
             WHERE s.project_id = {project} AND s.kind = 'http_header' AND s.availability = 'source_fetch'))"
    )
}

/// The condition that the runner `r` may take the queued job `j`, at this moment.
pub(crate) fn takes_job() -> String {
    format!(
        "j.status = 'queued' AND r.enabled = 1 AND {} AND (j.kind <> 'effect' OR {NO_EFFECT_RUNS})",
        may_take_job()
    )
}

/// The condition that the runner `r` may take the job `j` once its turn comes, and the runner is not paused.
fn may_take_job() -> String {
    format!(
        "{}
         AND EXISTS (SELECT 1 FROM json_each(r.systems) s WHERE s.value = j.target_system)
         AND NOT EXISTS (
             SELECT 1 FROM json_each(j.required_labels) l
             WHERE l.value NOT IN (SELECT value FROM json_each(r.labels)))
         AND ({TRUSTED} OR NOT (j.kind = 'effect' OR (j.kind = 'scratch' AND EXISTS (
             SELECT 1 FROM shelter_scratch_runs t WHERE t.job_id = j.id AND t.run_effects = 1))))",
        may_serve("j.project_id")
    )
}

/// Whether the enabled runner `id` may have secrets of `project`.
pub(crate) async fn is_trusted(
    db: &DatabaseConnection,
    id: &str,
    project: &ProjectId,
) -> Result<bool, DbErr> {
    let sql = format!(
        "SELECT 1 FROM ci_runners r
         WHERE r.id = ?1 AND r.enabled = 1 AND {TRUSTED}
           AND (r.scope_project_id IS NULL OR r.scope_project_id = ?2)"
    );
    let row = db.query_one_raw(statement(sql, [id.into(), project.as_str().into()]));
    Ok(row.await?.is_some())
}

/// Whether an enabled remote runner takes jobs of `project_id`, or of any project.
pub(crate) async fn has_enabled_runner(
    db: &DatabaseConnection,
    project_id: Option<&ProjectId>,
) -> Result<bool, DbErr> {
    let row = match project_id {
        Some(project) => {
            let sql = format!("SELECT 1 FROM ci_runners r WHERE {} LIMIT 1", serves("?1"));
            db.query_one_raw(statement(sql, [project.as_str().into()]))
                .await?
        }
        None => {
            db.query_one_raw(statement(
                "SELECT 1 FROM ci_runners WHERE enabled = 1 LIMIT 1",
                [],
            ))
            .await?
        }
    };
    Ok(row.is_some())
}

/// The Nix systems that jobs of `project_id` can run on: those of the runners that take them, and with
/// `local` that of this server.
pub(crate) async fn eligible_systems_conn<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    local: bool,
) -> Result<Vec<String>, DbErr> {
    systems_of(db, project_id, local, &serves("?1")).await
}

/// The systems of the runners `r` that the SQL condition `runners` is true for, with `?1` the project.
async fn systems_of(
    db: &impl ConnectionTrait,
    project_id: &ProjectId,
    local: bool,
    runners: &str,
) -> Result<Vec<String>, DbErr> {
    let sql = format!(
        "SELECT DISTINCT s.value FROM ci_runners r, json_each(r.systems) s WHERE {runners}"
    );
    let mut systems = BTreeSet::new();
    if local {
        systems.insert(local_system().to_owned());
    }
    for row in db
        .query_all_raw(statement(sql, [project_id.as_str().into()]))
        .await?
    {
        systems.insert(row.try_get_by_index(0)?);
    }
    Ok(systems.into_iter().collect())
}

/// Like [`eligible_systems_conn`], for jobs that take secrets, such as dry runs of effects.
pub(crate) async fn trusted_systems(
    db: &DatabaseConnection,
    project_id: &ProjectId,
    local: bool,
) -> Result<Vec<String>, DbErr> {
    let runners = format!("{} AND {TRUSTED}", serves("?1"));
    systems_of(db, project_id, local, &runners).await
}

/// An SQL expression: the job `j` waits for a runner, and there is none that would take it. A paused
/// one may come back, like one that is offline. `local` says whether this server runs jobs itself: a
/// `bool`, or an SQL expression.
pub(crate) fn abandoned(local: impl std::fmt::Display) -> String {
    format!(
        "(j.status = 'queued'
          AND NOT ({local} AND j.target_system = '{}' AND j.required_labels = '[]')
          AND NOT EXISTS (SELECT 1 FROM ci_runners r WHERE {}))",
        local_system(),
        may_take_job()
    )
}

pub(crate) async fn eligible_systems(
    db: &DatabaseConnection,
    project_id: &ProjectId,
    local: bool,
) -> Result<Vec<String>, DbErr> {
    eligible_systems_conn(db, project_id, local).await
}

fn require_admin(viewer: &SignedIn) -> ApiResult<()> {
    if !viewer.user().is_admin {
        return Err(ApiError::forbidden(
            "Only server admins may manage instance-wide CI runners",
        ));
    }
    Ok(())
}

async fn require_project_maintainer(
    state: &AppState,
    viewer: &SignedIn,
    path: &str,
) -> ApiResult<ProjectId> {
    let project = access::readable(&state.db, &viewer.user().id, path).await?;
    let can_maintain = read_project_header(&state.db, viewer.user(), path)
        .await?
        .is_some_and(|h| h.can_maintain);
    if !can_maintain {
        return Err(ApiError::forbidden(
            "Only project maintainers may manage project CI runners",
        ));
    }
    Ok(project.id)
}

#[treat::rpc(browser)]
pub async fn instance_ci_runners(
    state: &AppState,
    viewer: Extract<SignedIn>,
) -> ApiResult<RunnerListResponse> {
    require_admin(&viewer.0)?;
    let runners = list_runners(&state.db, None).await?;
    Ok(RunnerListResponse {
        origin: state.auth_runtime.origin.clone(),
        local_runner_enabled: state.ci.is_some(),
        runners,
    })
}

#[treat::rpc(browser)]
pub async fn create_instance_ci_runner(
    state: &AppState,
    viewer: Extract<SignedIn>,
    name: String,
    systems: Vec<String>,
    labels: Vec<String>,
    concurrency: i64,
) -> ApiResult<CreatedCiRunner> {
    require_admin(&viewer.0)?;
    create_runner(
        &state.db,
        None,
        &name,
        &systems,
        &labels,
        concurrency,
        viewer.user().id.as_str(),
    )
    .await
}

#[treat::rpc(browser)]
pub async fn toggle_instance_ci_runner(
    state: &AppState,
    viewer: Extract<SignedIn>,
    id: String,
    enabled: bool,
) -> ApiResult<bool> {
    require_admin(&viewer.0)?;
    Ok(set_runner_enabled(&state.db, &id, None, enabled).await?)
}

#[treat::rpc(browser)]
pub async fn set_instance_ci_runner_effects_trust(
    state: &AppState,
    viewer: Extract<SignedIn>,
    id: String,
    trusted: bool,
) -> ApiResult<bool> {
    require_admin(&viewer.0)?;
    Ok(set_runner_effects_trust(&state.db, &id, trusted).await?)
}

#[treat::rpc(browser)]
pub async fn delete_instance_ci_runner(
    state: &AppState,
    viewer: Extract<SignedIn>,
    id: String,
) -> ApiResult<bool> {
    require_admin(&viewer.0)?;
    Ok(delete_runner(&state.db, &id, None).await?)
}

#[treat::rpc(browser)]
pub async fn project_ci_runners(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<RunnerListResponse> {
    let project_id = require_project_maintainer(state, &viewer.0, &path).await?;
    let runners = list_runners(&state.db, Some(&project_id)).await?;
    Ok(RunnerListResponse {
        origin: state.auth_runtime.origin.clone(),
        local_runner_enabled: state.ci.is_some(),
        runners,
    })
}

#[treat::rpc(browser)]
pub async fn create_project_ci_runner(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    name: String,
    systems: Vec<String>,
    labels: Vec<String>,
    concurrency: i64,
) -> ApiResult<CreatedCiRunner> {
    let project_id = require_project_maintainer(state, &viewer.0, &path).await?;
    create_runner(
        &state.db,
        Some(&project_id),
        &name,
        &systems,
        &labels,
        concurrency,
        viewer.user().id.as_str(),
    )
    .await
}

#[treat::rpc(browser)]
pub async fn toggle_project_ci_runner(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    id: String,
    enabled: bool,
) -> ApiResult<bool> {
    let project_id = require_project_maintainer(state, &viewer.0, &path).await?;
    Ok(set_runner_enabled(&state.db, &id, Some(&project_id), enabled).await?)
}

#[treat::rpc(browser)]
pub async fn delete_project_ci_runner(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    id: String,
) -> ApiResult<bool> {
    let project_id = require_project_maintainer(state, &viewer.0, &path).await?;
    Ok(delete_runner(&state.db, &id, Some(&project_id)).await?)
}

/// Manages remote CI runners from the server CLI (`shelter-server runner ...`).
#[derive(Args, Debug)]
pub struct RunnerArgs {
    #[command(subcommand)]
    pub command: RunnerCommand,
}

#[derive(Subcommand, Debug)]
pub enum RunnerCommand {
    /// Registers a new remote CI runner and prints its one-time bearer token (`shlr_...`).
    Create {
        /// Human-readable runner name (e.g. `hetzner-arm-1`).
        #[arg(long)]
        name: String,
        /// Optional project path (`owner/repo`) to scope this runner to a single project.
        #[arg(long)]
        project: Option<String>,
        /// Nix system(s) this runner builds (repeatable; defaults to this server's).
        #[arg(long = "system")]
        systems: Vec<String>,
        /// Custom capability label(s) (repeatable, e.g. `--label big-ram`).
        #[arg(long = "label")]
        labels: Vec<String>,
        /// Max concurrent jobs advertised by this runner.
        #[arg(long, default_value_t = 1)]
        concurrency: i64,
        /// Lets an instance-wide runner run effects and fetch private flake inputs, which takes
        /// secrets of the projects. A runner of one project always may.
        #[arg(long, default_value_t = false)]
        trusted_for_effects: bool,
    },
    /// Lists registered CI runners.
    List {
        /// Filter to runners scoped to a specific project path (`owner/repo`).
        #[arg(long)]
        project: Option<String>,
    },
    /// Enables a paused runner.
    Enable { id: String },
    /// Pauses a runner so it stops claiming new jobs.
    Disable { id: String },
    /// Permanently revokes and deletes a runner.
    Revoke { id: String },
}

async fn resolve_cli_project(db: &DatabaseConnection, path: &str) -> anyhow::Result<ProjectId> {
    let row = db
        .query_one_raw(statement(
            "SELECT id FROM projects WHERE path = ?",
            [path.trim().into()],
        ))
        .await?
        .with_context(|| format!("no project {path:?}"))?;
    let id: String = row.try_get_by_index(0)?;
    Ok(ProjectId::parse(&id)?)
}

pub async fn run_cli(storage: Arc<Storage>, args: RunnerArgs) -> anyhow::Result<()> {
    let db = db::connect_sqlite(storage.pool().clone());
    db::sync_schema(&db).await?;
    match args.command {
        RunnerCommand::Create {
            name,
            project,
            systems,
            labels,
            concurrency,
            trusted_for_effects,
        } => {
            let scope = match project.as_deref() {
                Some(path) => Some(resolve_cli_project(&db, path).await?),
                None => None,
            };
            let created = create_runner(
                &db,
                scope.as_ref(),
                &name,
                &systems,
                &labels,
                concurrency,
                &UserId::new().into_string(),
            )
            .await
            .map_err(|err| anyhow::anyhow!("{}", err.message))?;
            if trusted_for_effects && scope.is_none() {
                set_runner_effects_trust(&db, &created.runner.id, true).await?;
            }
            eprintln!(
                "Created CI runner {} ({:?}, systems: {}, labels: {}). Token is shown only once:",
                created.runner.id,
                created.runner.name,
                created.runner.systems.join(", "),
                if created.runner.labels.is_empty() {
                    "none".to_owned()
                } else {
                    created.runner.labels.join(", ")
                }
            );
            println!("{}", created.token);
        }
        RunnerCommand::List { project } => {
            let scope = match project.as_deref() {
                Some(path) => Some(resolve_cli_project(&db, path).await?),
                None => None,
            };
            let runners = list_runners(&db, scope.as_ref()).await?;
            if runners.is_empty() {
                println!("No CI runners registered.");
            }
            for r in runners {
                let state = if !r.enabled {
                    "paused"
                } else if r.online {
                    "online"
                } else {
                    "offline"
                };
                println!(
                    "{}  {:?}  [{}]  systems={}  labels={}  active={}/{}",
                    r.id,
                    r.name,
                    state,
                    r.systems.join(","),
                    if r.labels.is_empty() {
                        "-".to_owned()
                    } else {
                        r.labels.join(",")
                    },
                    r.active_jobs,
                    r.concurrency
                );
            }
        }
        RunnerCommand::Enable { id } => {
            let res = db
                .execute_raw(statement(
                    "UPDATE ci_runners SET enabled = 1 WHERE id = ?",
                    [id.as_str().into()],
                ))
                .await?;
            anyhow::ensure!(res.rows_affected() > 0, "no runner {id}");
            println!("Enabled runner {id}");
        }
        RunnerCommand::Disable { id } => {
            let res = db
                .execute_raw(statement(
                    "UPDATE ci_runners SET enabled = 0 WHERE id = ?",
                    [id.as_str().into()],
                ))
                .await?;
            anyhow::ensure!(res.rows_affected() > 0, "no runner {id}");
            println!("Disabled runner {id}");
        }
        RunnerCommand::Revoke { id } => {
            let res = db
                .execute_raw(statement(
                    "DELETE FROM ci_runners WHERE id = ?",
                    [id.as_str().into()],
                ))
                .await?;
            anyhow::ensure!(res.rows_affected() > 0, "no runner {id}");
            println!("Revoked runner {id}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;

    #[tokio::test]
    async fn creates_lists_toggles_and_deletes_instance_and_project_runners() {
        let f = ProjectFixture::new("alice/demo").await;
        let db = &f.state.db;
        let project_id = rows::project_id(&*f.project().await);

        // Instance runner
        let inst = create_runner(
            db,
            None,
            "hetzner-arm-1",
            &["aarch64-linux".into()],
            &["big-ram".into(), "nvme".into()],
            2,
            f.alice.user.id.as_str(),
        )
        .await
        .unwrap();
        assert!(inst.token.starts_with(RUNNER_TOKEN_PREFIX));
        assert_eq!(inst.runner.systems, vec!["aarch64-linux"]);
        assert_eq!(inst.runner.labels, vec!["big-ram", "nvme"]);
        assert!(inst.runner.enabled);
        assert!(!inst.runner.online);

        // Token lookup works only on exact raw token
        let found = find_by_token(db, &inst.token).await.unwrap().unwrap();
        assert_eq!(found.id, inst.runner.id);
        assert!(find_by_token(db, "shlr_wrong").await.unwrap().is_none());

        // Project-scoped runner isolated from instance list
        let proj = create_runner(
            db,
            Some(&project_id),
            "demo-builder",
            &["x86_64-linux".into()],
            &[],
            1,
            f.alice.user.id.as_str(),
        )
        .await
        .unwrap();
        assert_eq!(
            proj.runner.scope_project_id.as_deref(),
            Some(project_id.as_str())
        );

        let inst_list = list_runners(db, None).await.unwrap();
        assert_eq!(inst_list.len(), 1);
        assert_eq!(inst_list[0].id, inst.runner.id);

        let proj_list = list_runners(db, Some(&project_id)).await.unwrap();
        assert_eq!(proj_list.len(), 1);
        assert_eq!(proj_list[0].id, proj.runner.id);

        // Eligible systems combine instance + project runners
        let systems = eligible_systems(db, &project_id, false).await.unwrap();
        assert_eq!(systems, vec!["aarch64-linux", "x86_64-linux"]);

        // Scope check prevents instance delete from removing project runner and vice versa
        assert!(!delete_runner(db, &proj.runner.id, None).await.unwrap());
        assert!(
            !set_runner_enabled(db, &inst.runner.id, Some(&project_id), false)
                .await
                .unwrap()
        );

        // Pause project runner removes its system from eligible_systems
        assert!(
            set_runner_enabled(db, &proj.runner.id, Some(&project_id), false)
                .await
                .unwrap()
        );
        let systems = eligible_systems(db, &project_id, false).await.unwrap();
        assert_eq!(systems, vec!["aarch64-linux"]);

        // Delete both
        assert!(
            delete_runner(db, &proj.runner.id, Some(&project_id))
                .await
                .unwrap()
        );
        assert!(delete_runner(db, &inst.runner.id, None).await.unwrap());
        assert!(!has_enabled_runner(db, Some(&project_id)).await.unwrap());
    }
}
