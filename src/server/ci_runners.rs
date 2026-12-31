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
//!
//! Whoever holds a token gets sources and secrets, so a runner works only while the person who answers
//! for it may still register one: see [`STOPPED`], which every query about work goes through. Someone
//! else can take a runner over, which gives it a new token.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use clap::{Args, Subcommand};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult};
use sha2::Digest as _;
use shelter_proto::runner::{
    CacheClear, RUNNER_PROTOCOL, RUNNER_TOKEN_PREFIX, normalize_labels, normalize_systems,
    validate_runner_name,
};
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci_automation::local_system;
use crate::server::ci_effects::NO_EFFECT_RUNS;
use crate::server::ci_runner_api;
use crate::server::db::{self, write_txn};
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects::can_maintain;
use crate::server::query::{column, exists, scalar, statement};
use crate::server::storage::{Storage, now_millis};
use crate::server::typeid::{CiRunnerId, ProjectId};

/// A runner whose last poll/heartbeat was within this window is considered online.
pub(crate) const ONLINE_WINDOW_MS: i64 = 90_000;

/// Who answers for a runner that was made on the server's command line, in place of a user's ID.
pub(crate) const SERVER: &str = "server";

pub(crate) const SCHEMA: &[&str] = &[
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
             -- Who answers for the runner: a user's ID or `server`.
             owner_id TEXT NOT NULL,
             created_at INTEGER NOT NULL,
             -- The version of the runner protocol in its last poll.
             protocol INTEGER
         )",
        // The runners that a restore of the server paused, and that nobody resumed or paused since.
        "CREATE TABLE IF NOT EXISTS ci_restored_runners (
             runner_id TEXT PRIMARY KEY REFERENCES ci_runners (id) ON DELETE CASCADE
         ) WITHOUT ROWID",
        // What runners need to know of a project. One without a row has the defaults.
        "CREATE TABLE IF NOT EXISTS ci_projects (
             project_id TEXT PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
             -- Counts how often the build cache was cleared. Remote runners name their caches by it.
             cache_generation INTEGER NOT NULL DEFAULT 0,
             -- A runner that served the project was removed, so its required checks stay required.
             lost_runner INTEGER NOT NULL DEFAULT 0,
             -- The labels that a runner needs for the project's jobs.
             required_labels TEXT NOT NULL DEFAULT '[]',
             -- The build cache was or is to be cleared, so no job adds to the binary cache before the
             -- next build of trunk.
             cache_held INTEGER NOT NULL DEFAULT 0
         ) WITHOUT ROWID",
        // The runners that may still have files of build caches from before a generation.
        "CREATE TABLE IF NOT EXISTS ci_cache_clears (
             runner_id TEXT NOT NULL REFERENCES ci_runners (id) ON DELETE CASCADE,
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             generation INTEGER NOT NULL,
             PRIMARY KEY (runner_id, project_id)
         ) WITHOUT ROWID",
        "CREATE INDEX IF NOT EXISTS ci_runners_scope ON ci_runners (scope_project_id, enabled)",
];

/// SHA-256 hex digest of a bearer token (`shlr_...` or `shlj_...`).
pub(crate) fn hash_token(token: &str) -> String {
    hex::encode(sha2::Sha256::digest(token.as_bytes()))
}

/// A new token that starts with `prefix`.
pub(crate) fn mint_token(prefix: &str) -> anyhow::Result<String> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).context("generate random runner token")?;
    Ok(format!("{prefix}{}", hex::encode(bytes)))
}

/// Why a runner gets no work, sources or secrets: the person who answers for it lost the right to
/// register it.
#[treat::schema(rename_all = "snake_case")]
#[shelter_macros::stored_enum]
pub enum RunnerStop {
    /// Their account is gone.
    AccountGone,
    Banned,
    /// They are no longer a server admin, and the runner is for all projects.
    NotAdmin,
    /// They no longer maintain the runner's project.
    NotMaintainer,
}

/// An SQL expression: the [`RunnerStop`] of the runner `r`, or `NULL` while it may work. It looks at the
/// roles as they are now, so nothing has to stop runners when a role changes, and a role that comes back
/// brings them back.
pub(crate) const STOPPED: &str = "(CASE
    WHEN r.owner_id = 'server' THEN NULL
    WHEN NOT EXISTS (SELECT 1 FROM users u WHERE u.id = r.owner_id) THEN 'account_gone'
    WHEN EXISTS (SELECT 1 FROM treat_auth_accounts a WHERE a.user_id = r.owner_id AND a.banned) THEN 'banned'
    WHEN EXISTS (SELECT 1 FROM users u WHERE u.id = r.owner_id AND u.is_admin) THEN NULL
    WHEN r.scope_project_id IS NULL THEN 'not_admin'
    WHEN EXISTS (
        SELECT 1 FROM projects s JOIN projects g ON g.id = coalesce(s.parent_id, s.id)
        WHERE s.id = r.scope_project_id AND (g.owner_id = r.owner_id OR EXISTS (
            SELECT 1 FROM project_collaborators c
            WHERE c.project_id = g.id AND c.user_id = r.owner_id AND NOT c.pending_invite
              AND c.role IN ('maintainer', 'admin')))) THEN NULL
    ELSE 'not_maintainer' END)";

/// An SQL condition: the runner `r` is neither paused nor [`STOPPED`].
pub(crate) fn active() -> String {
    format!("(r.enabled = 1 AND {STOPPED} IS NULL)")
}

#[derive(Clone, Debug, FromQueryResult)]
pub(crate) struct RunnerRow {
    pub id: String,
    pub token_hash: String,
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
    pub protocol: Option<i64>,
    /// The username of who answers for it; `None` for the server's operator, or if they are gone.
    pub owner: Option<String>,
    pub stopped: Option<RunnerStop>,
    pub pending_clears: i64,
}

/// Selects every [`RunnerRow`].
fn select_runners() -> String {
    format!(
        "SELECT r.id, r.token_hash, r.name, r.scope_project_id, r.systems, r.labels, r.concurrency,
                r.image_id, r.version, r.enabled, r.trusted_for_effects, r.active_jobs, r.last_seen_at,
                r.created_at, r.protocol,
                (SELECT u.username FROM users u WHERE u.id = r.owner_id) AS owner,
                {STOPPED} AS stopped,
                (SELECT count(*) FROM ci_cache_clears c WHERE c.runner_id = r.id) AS pending_clears
         FROM ci_runners r"
    )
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
    /// The username of who answers for the runner, or `None` for the operator of the server.
    pub owner: Option<String>,
    /// Why it gets no work until someone takes it over.
    pub stopped: Option<RunnerStop>,
    /// Its version speaks another protocol than this server, which refuses it.
    pub outdated: bool,
    /// How many projects' cleared build caches it still has to delete from its disk.
    pub pending_clears: i64,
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
    /// The labels that a runner needs for jobs of the project. Empty for the list of the server.
    pub required_labels: Vec<String>,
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
            owner: self.owner,
            stopped: self.stopped,
            outdated: self
                .protocol
                .is_some_and(|protocol| protocol != i64::from(RUNNER_PROTOCOL)),
            pending_clears: self.pending_clears,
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
    let sql = format!("{} WHERE r.token_hash = ?", select_runners());
    RunnerRow::find_by_statement(statement(sql, [digest.into()]))
        .one(db)
        .await
}

/// The runners `r` that `rest`, the end of the SQL query, selects.
async fn summaries(
    db: &impl ConnectionTrait,
    rest: &str,
    values: impl IntoIterator<Item = sea_orm::Value>,
) -> Result<Vec<CiRunnerSummary>, DbErr> {
    let sql = format!("{} {rest}", select_runners());
    let rows = RunnerRow::find_by_statement(statement(sql, values));
    let rows = rows.all(db).await?.into_iter();
    let now = now_millis();
    Ok(rows.map(|row| row.into_summary(now)).collect())
}

async fn summary(db: &impl ConnectionTrait, id: &str) -> Result<CiRunnerSummary, DbErr> {
    let found = summaries(db, "WHERE r.id = ?", [id.into()]).await?.pop();
    found.ok_or_else(|| DbErr::RecordNotFound(format!("the runner {id}")))
}

/// Registers a runner for which `owner` answers: a user's ID or [`SERVER`].
pub(crate) async fn create_runner(
    db: &DatabaseConnection,
    scope_project_id: Option<&ProjectId>,
    name: &str,
    systems: &[String],
    labels: &[String],
    concurrency: i64,
    owner: &str,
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
    let token = mint_token(RUNNER_TOKEN_PREFIX).map_err(ApiError::from)?;
    let token_hash = hash_token(&token);
    let systems_json = serde_json::to_string(&systems).map_err(anyhow::Error::from)?;
    let labels_json = serde_json::to_string(&labels).map_err(anyhow::Error::from)?;
    let now = now_millis();

    // Nobody would ever see the token of a runner that can't be read back.
    let txn = write_txn(db).await?;
    txn.execute_raw(statement(
        "INSERT INTO ci_runners
             (id, name, scope_project_id, token_hash, systems, labels, concurrency,
              owner_id, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        [
            id.as_str().into(),
            name.into(),
            scope_project_id.map(ProjectId::as_str).into(),
            token_hash.into(),
            systems_json.into(),
            labels_json.into(),
            concurrency.into(),
            owner.into(),
            now.into(),
        ],
    ))
    .await?;

    let runner = summary(&txn, id.as_str()).await?;
    txn.commit().await?;
    Ok(CreatedCiRunner { token, runner })
}

/// How long a takeover waits for the old jobs of the runner to be free.
const END_LEASES: Duration = Duration::from_secs(5);

/// What the lease tokens of a runner that was taken over become, before the ID of the job.
pub(crate) const VOID_LEASE: &str = "ended:";
/// Why a job of such a runner is lost.
pub(crate) const TAKEN_OVER: &str = "Someone else took the runner over.";

/// Makes the user `owner` answer for the runner `id`, with a new token: whoever answered for it until
/// now may still know the old one, and hold its machine. The jobs it has go back to the queue. An effect
/// that it started ends with its lease: the old machine may not know before that it has to stop, and the
/// next effect of the bookmark must not run beside it.
pub(crate) async fn take_over_runner(
    state: &AppState,
    id: &str,
    scope_project_id: Option<&ProjectId>,
    owner: &str,
) -> ApiResult<CreatedCiRunner> {
    let token = mint_token(RUNNER_TOKEN_PREFIX).map_err(ApiError::from)?;
    let txn = write_txn(&state.db).await?;
    let changed = txn
        .execute_raw(statement(
            "UPDATE ci_runners SET owner_id = ?, token_hash = ? WHERE id = ? AND scope_project_id IS ?",
            [
                owner.into(),
                hash_token(&token).into(),
                id.into(),
                scope_project_id.map(ProjectId::as_str).into(),
            ],
        ))
        .await?;
    if changed.rows_affected() == 0 {
        return Err(ApiError::not_found(
            "runner_not_found",
            "This runner was removed. Reload the page.",
        ));
    }
    // The tokens of its leases would work again as well.
    txn.execute_raw(statement(
        "UPDATE sandbox_jobs SET lease_token_hash = ? || id WHERE runner_id = ? AND status = 'running'",
        [VOID_LEASE.into(), id.into()],
    ))
    .await?;
    let runner = summary(&txn, id).await?;
    txn.commit().await?;
    // Only this answer has the token, so nothing after the commit may keep it back. What is left of the
    // leases ends with their time.
    let (state, id) = (state.clone(), id.to_owned());
    let ended = tokio::spawn(async move {
        if let Err(error) = ci_runner_api::end_leases(&state, &id, TAKEN_OVER).await {
            tracing::warn!(
                runner = id,
                "could not end the leases of a runner yet: {error:#}"
            );
        }
    });
    let _ = tokio::time::timeout(END_LEASES, ended).await;
    Ok(CreatedCiRunner { token, runner })
}

/// Pauses all runners in the database `txn`, which is from a backup: someone may have removed one since, because a
/// stranger had its token. Whoever may pause a runner can resume it. Their jobs go back to the queue, as if they had
/// never started. Effects must have ended before ([`ci_effects::end_restored`]). Gives how many were not paused yet.
///
/// [`ci_effects::end_restored`]: crate::server::ci_effects::end_restored
pub(crate) async fn pause_restored(txn: &impl ConnectionTrait) -> Result<u64, DbErr> {
    let again = "UPDATE sandbox_jobs
                 SET status = 'queued', runner_id = NULL, lease_token_hash = NULL, lease_expires_at = NULL,
                     log = NULL, earlier_attempts = earlier_attempts + 1
                 WHERE status = 'running' AND kind <> 'effect'";
    txn.execute_raw(statement(again, [])).await?;
    txn.execute_unprepared(
        "INSERT INTO ci_restored_runners SELECT id FROM ci_runners WHERE enabled = 1
         ON CONFLICT DO NOTHING",
    )
    .await?;
    let pause = "UPDATE ci_runners SET enabled = 0 WHERE enabled = 1";
    Ok(txn.execute_raw(statement(pause, [])).await?.rows_affected())
}

pub(crate) async fn list_runners(
    db: &DatabaseConnection,
    scope_project_id: Option<&ProjectId>,
) -> Result<Vec<CiRunnerSummary>, DbErr> {
    let rest = "WHERE r.scope_project_id IS ? ORDER BY r.created_at DESC, r.id DESC";
    summaries(db, rest, [scope_project_id.map(ProjectId::as_str).into()]).await
}

pub(crate) async fn set_runner_enabled(
    db: &DatabaseConnection,
    id: &str,
    scope_project_id: Option<&ProjectId>,
    enabled: bool,
) -> Result<bool, DbErr> {
    let scope = scope_project_id.map(ProjectId::as_str);
    let txn = write_txn(db).await?;
    let changed = txn
        .execute_raw(statement(
            "UPDATE ci_runners SET enabled = ? WHERE id = ? AND scope_project_id IS ?",
            [i64::from(enabled).into(), id.into(), scope.into()],
        ))
        .await?;
    if changed.rows_affected() == 0 {
        return Ok(false);
    }
    // From now on, this is the pause of a person.
    let forget = "DELETE FROM ci_restored_runners WHERE runner_id = ?";
    txn.execute_raw(statement(forget, [id.into()])).await?;
    txn.commit().await?;
    Ok(true)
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

/// Removes a runner. The projects that it served keep their required checks ([`checks_configured`]),
/// unless it never connected.
pub(crate) async fn delete_runner(
    db: &DatabaseConnection,
    id: &str,
    scope_project_id: Option<&ProjectId>,
) -> Result<bool, DbErr> {
    let scope = scope_project_id.map(ProjectId::as_str);
    let txn = write_txn(db).await?;
    let sql = "DELETE FROM ci_runners WHERE id = ? AND scope_project_id IS ?
               RETURNING last_seen_at IS NOT NULL";
    let Some(was_seen) = scalar(&txn, sql, [id.into(), scope.into()]).await? else {
        return Ok(false);
    };
    if was_seen {
        txn.execute_raw(statement(
            "INSERT INTO ci_projects (project_id, lost_runner)
             SELECT id, 1 FROM projects WHERE ?1 IS NULL OR id = ?1
             ON CONFLICT (project_id) DO UPDATE SET lost_runner = 1",
            [scope.into()],
        ))
        .await?;
    }
    txn.commit().await?;
    Ok(true)
}

/// Whether the runner `r` may have a project's secrets: an admin said so, or it is the project's own and
/// takes no jobs of others.
pub(crate) const TRUSTED: &str = "(r.trusted_for_effects = 1 OR r.scope_project_id IS NOT NULL)";

/// The condition that the job in the row `job` builds the production site of its project, whose runner says
/// what the site shows, or adds packages of the same flake to the binary cache, which keeps the first it gets.
/// The jobs of a server that hosts none are like any others.
fn builds_site(job: &str) -> String {
    format!(
        "({job}.kind IN ('trunk', 'cache') AND EXISTS (
             SELECT 1 FROM site_environments e WHERE e.project_id = {job}.project_id
                 AND e.proposal_id IS NULL AND e.hosted AND e.system = {job}.target_system))"
    )
}

/// The condition that the runner `r` takes jobs of the project that the SQL expression `project` names.
fn serves(project: &str) -> String {
    format!("{} AND {}", active(), may_serve(project))
}

/// Like [`serves`], also for a paused or stopped runner. It needs all labels that the project asks for.
/// Fetching the project's private flake inputs takes a secret, so all its jobs need a trusted runner.
fn may_serve(project: &str) -> String {
    format!(
        "(r.scope_project_id IS NULL OR r.scope_project_id = {project})
         AND NOT EXISTS (
             SELECT 1 FROM ci_projects asks, json_each(asks.required_labels) l
             WHERE asks.project_id = {project}
               AND l.value NOT IN (SELECT value FROM json_each(r.labels)))
         AND ({TRUSTED} OR NOT EXISTS (
             SELECT 1 FROM project_secrets s
             WHERE s.project_id = {project} AND s.kind = 'http_header' AND s.availability = 'source_fetch'))"
    )
}

/// The condition that the runner `r` may take the queued job `j`, at this moment.
pub(crate) fn takes_job() -> String {
    format!(
        "j.status = 'queued' AND {} AND {} AND (j.kind <> 'effect' OR {NO_EFFECT_RUNS})",
        active(),
        may_take_job()
    )
}

/// The condition that the runner `r` may take the job `j` once its turn comes, and the runner is neither
/// paused nor stopped.
pub(crate) fn may_take_job() -> String {
    format!(
        "{}
         AND EXISTS (SELECT 1 FROM json_each(r.systems) s WHERE s.value = j.target_system)
         AND ({TRUSTED} OR NOT (j.kind = 'effect' OR (j.kind = 'scratch' AND EXISTS (
             SELECT 1 FROM shelter_scratch_runs t WHERE t.job_id = j.id AND t.run_effects = 1)) OR {}))",
        may_serve("j.project_id"),
        builds_site("j")
    )
}

/// The condition that this server's own runner, which has no labels, takes jobs of the project that the
/// SQL expression `project` names.
pub(crate) fn local_serves(project: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM ci_projects asks
                     WHERE asks.project_id = {project} AND asks.required_labels <> '[]')"
    )
}

/// The condition that the runner that has a row of `sandbox_jobs` may keep the job. Someone can pause it or
/// take its trust away, and who answers for it can lose the right to do that.
pub(crate) fn keeps_job() -> String {
    format!(
        "EXISTS (SELECT 1 FROM ci_runners r WHERE r.id = runner_id AND {}
                 AND ({TRUSTED} OR NOT (kind = 'effect' OR {})))",
        active(),
        builds_site("sandbox_jobs")
    )
}

/// The condition that the job in the row `job`, which a runner has, is with this server or an active runner
/// that may have secrets.
pub(crate) fn builder_is_trusted(job: &str) -> String {
    format!(
        "({job}.runner_id IS NULL OR EXISTS (
             SELECT 1 FROM ci_runners r WHERE r.id = {job}.runner_id AND {} AND {TRUSTED}))",
        active()
    )
}

/// Whether the active runner `id` may have secrets of `project`.
pub(crate) async fn is_trusted(
    db: &DatabaseConnection,
    id: &str,
    project: &ProjectId,
) -> Result<bool, DbErr> {
    let sql = format!(
        "SELECT 1 FROM ci_runners r
         WHERE r.id = ?1 AND {} AND {TRUSTED}
           AND (r.scope_project_id IS NULL OR r.scope_project_id = ?2)",
        active()
    );
    exists(db, sql, [id.into(), project.as_str().into()]).await
}

/// Whether a remote runner takes jobs of `project`, also when it is paused or stopped: checks wait for it.
pub(crate) async fn has_runner(
    db: &DatabaseConnection,
    project: &ProjectId,
) -> Result<bool, DbErr> {
    let sql = format!(
        "SELECT 1 FROM ci_runners r WHERE {} LIMIT 1",
        may_serve("?1")
    );
    exists(db, sql, [project.as_str().into()]).await
}

/// Whether remote runners check the proposals of `project`, so that a merge can need these checks. True
/// from the first runner for it on, whatever happens to that: only the merge rules, which take a project
/// admin, can waive a check, and not who pauses or removes a runner or adds a secret.
pub(crate) async fn checks_configured(
    db: &DatabaseConnection,
    project: &ProjectId,
) -> Result<bool, DbErr> {
    let sql = "SELECT 1 FROM ci_runners WHERE scope_project_id IS NULL OR scope_project_id = ?1
         UNION ALL SELECT 1 FROM ci_projects WHERE project_id = ?1 AND lost_runner = 1 LIMIT 1";
    exists(db, sql, [project.as_str().into()]).await
}

/// Why checks of `project` don't run, for its proposals: a system's runners are paused or stopped, or
/// there are none any more. `None` if nothing is amiss.
pub(crate) async fn missing_runner(
    db: &DatabaseConnection,
    project: &ProjectId,
    local: bool,
) -> Result<Option<String>, DbErr> {
    let ready = eligible_systems(db, project, local).await?;
    let mut waiting = check_systems(db, project, local).await?;
    if waiting.is_empty() {
        // This server's own runner lacks a label that the project asks for.
        let configured = local || checks_configured(db, project).await?;
        return Ok(configured.then(|| {
            "No CI runner takes this project's jobs. A maintainer can add one with the required \
             labels, or change these, in the project's settings."
                .to_owned()
        }));
    }
    waiting.retain(|system| !ready.contains(system));
    Ok((!waiting.is_empty()).then(|| {
        format!(
            "The CI runners for {} are paused or stopped, so their checks wait. A maintainer, or a \
             server admin for runners of all projects, can resume or take over one in the settings.",
            waiting.join(" and ")
        )
    }))
}

/// The Nix systems that jobs of `project_id` can run on: those of the runners that take them, and with
/// `local` that of this server.
pub(crate) async fn eligible_systems(
    db: &impl ConnectionTrait,
    project_id: &ProjectId,
    local: bool,
) -> Result<Vec<String>, DbErr> {
    systems_of(db, project_id, local, &serves("?1")).await
}

/// The Nix systems that pushes to `project_id` are built on: [`eligible_systems`], and those of the runners that a
/// restore paused ([`pause_restored`]), whose builds wait for someone to resume them.
pub(crate) async fn push_systems(
    db: &impl ConnectionTrait,
    project_id: &ProjectId,
    local: bool,
) -> Result<Vec<String>, DbErr> {
    let runners = format!(
        "(r.enabled = 1 OR r.id IN (SELECT runner_id FROM ci_restored_runners))
         AND {STOPPED} IS NULL AND {}",
        may_serve("?1")
    );
    systems_of(db, project_id, local, &runners).await
}

/// The Nix systems on which proposals of `project_id` are checked: [`eligible_systems`], and those of
/// paused and stopped runners, whose checks wait.
pub(crate) async fn check_systems(
    db: &impl ConnectionTrait,
    project_id: &ProjectId,
    local: bool,
) -> Result<Vec<String>, DbErr> {
    systems_of(db, project_id, local, &may_serve("?1")).await
}

/// The systems of the runners `r` that the SQL condition `runners` is true for, with `?1` the project.
async fn systems_of(
    db: &impl ConnectionTrait,
    project_id: &ProjectId,
    local: bool,
    runners: &str,
) -> Result<Vec<String>, DbErr> {
    let sql = format!(
        "SELECT DISTINCT s.value FROM ci_runners r, json_each(r.systems) s WHERE {runners}
         UNION SELECT ?2 WHERE ?3 AND {}",
        local_serves("?1")
    );
    let values = [
        project_id.as_str().into(),
        local_system().into(),
        local.into(),
    ];
    let systems: BTreeSet<String> = column(db, sql, values).await?;
    Ok(systems.into_iter().collect())
}

/// Like [`eligible_systems`], for jobs that take secrets, such as dry runs of effects.
pub(crate) async fn trusted_systems(
    db: &DatabaseConnection,
    project_id: &ProjectId,
    local: bool,
) -> Result<Vec<String>, DbErr> {
    let runners = format!("{} AND {TRUSTED}", serves("?1"));
    systems_of(db, project_id, local, &runners).await
}

/// An SQL expression: the job `j` waits for a runner, and there is none that would take it. A paused
/// one may come back, like one that is offline, and a stopped one may be taken over. `local` says whether
/// this server runs jobs itself: a `bool`, or an SQL expression.
pub(crate) fn abandoned(local: impl std::fmt::Display) -> String {
    format!(
        "(j.status = 'queued'
          AND NOT ({local} AND j.target_system = '{}' AND {})
          AND NOT EXISTS (SELECT 1 FROM ci_runners r WHERE {}))",
        local_system(),
        local_serves("j.project_id"),
        may_take_job()
    )
}

/// `cache`, a build cache of `project`, as remote runners name it now. After a clear that is another
/// one, so no runner uses an old one again, whether it was connected at the time or not.
pub(crate) async fn remote_cache(
    db: &DatabaseConnection,
    project: &ProjectId,
    cache: &str,
) -> Result<String, DbErr> {
    let sql = "SELECT cache_generation FROM ci_projects WHERE project_id = ?";
    let generation = scalar(db, sql, [project.as_str().into()]).await?;
    Ok(CacheClear::cache_name(cache, generation.unwrap_or(0)))
}

/// Ends the additions to the binary cache of `project` until the next build of trunk: deletes the jobs
/// that wait, and keeps a running one from starting another package or queueing another job.
pub(crate) async fn hold_cache_jobs(db: &impl ConnectionTrait, project: &str) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "INSERT INTO ci_projects (project_id, cache_held) VALUES (?, 1)
         ON CONFLICT (project_id) DO UPDATE SET cache_held = 1",
        [project.into()],
    ))
    .await?;
    db.execute_raw(statement(
        "DELETE FROM sandbox_jobs WHERE project_id = ? AND kind = 'cache' AND status = 'queued'",
        [project.into()],
    ))
    .await?;
    Ok(())
}

/// Whether [`hold_cache_jobs`] holds for `project`.
pub(crate) async fn cache_jobs_held(
    db: &impl ConnectionTrait,
    project: &ProjectId,
) -> Result<bool, DbErr> {
    let held = "SELECT 1 FROM ci_projects WHERE project_id = ? AND cache_held = 1";
    exists(db, held, [project.as_str().into()]).await
}

/// Gives the build caches of `project` on remote runners new names ([`remote_cache`]), and asks every
/// runner that may have old ones to delete them.
pub(crate) async fn clear_remote_caches(
    db: &impl ConnectionTrait,
    project: &str,
) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "INSERT INTO ci_projects (project_id, cache_generation) VALUES (?, 1)
         ON CONFLICT (project_id) DO UPDATE SET cache_generation = cache_generation + 1",
        [project.into()],
    ))
    .await?;
    db.execute_raw(statement(
        "INSERT INTO ci_cache_clears (runner_id, project_id, generation)
         SELECT r.id, p.project_id, p.cache_generation FROM ci_runners r, ci_projects p
         WHERE p.project_id = ?1 AND (r.scope_project_id IS NULL OR r.scope_project_id = ?1)
           AND r.last_seen_at IS NOT NULL
         ON CONFLICT (runner_id, project_id) DO UPDATE SET generation = excluded.generation",
        [project.into()],
    ))
    .await?;
    Ok(())
}

/// The runners that still have to delete old build caches of `project`.
pub(crate) async fn runners_to_clear(
    db: &impl ConnectionTrait,
    project: &str,
) -> Result<Vec<CiRunnerSummary>, DbErr> {
    let rest = "WHERE EXISTS (SELECT 1 FROM ci_cache_clears c WHERE c.runner_id = r.id AND c.project_id = ?)
                ORDER BY r.name, r.id";
    summaries(db, rest, [project.into()]).await
}

/// Records which `cleared` caches the runner `id` has deleted, and gives what is left for it to delete.
pub(crate) async fn note_cleared(
    db: &DatabaseConnection,
    id: &str,
    cleared: &[CacheClear],
) -> Result<Vec<CacheClear>, DbErr> {
    #[derive(FromQueryResult)]
    struct Row {
        project_id: String,
        generation: i64,
    }
    for clear in cleared {
        db.execute_raw(statement(
            "DELETE FROM ci_cache_clears WHERE runner_id = ? AND project_id = ? AND generation <= ?",
            [
                id.into(),
                clear.project.as_str().into(),
                clear.generation.into(),
            ],
        ))
        .await?;
    }
    let rows = Row::find_by_statement(statement(
        "SELECT project_id, generation FROM ci_cache_clears WHERE runner_id = ?",
        [id.into()],
    ));
    let rows = rows.all(db).await?.into_iter();
    Ok(rows
        .map(|row| CacheClear {
            project: row.project_id,
            generation: row.generation,
        })
        .collect())
}

/// The labels that a runner needs for jobs of `project`.
async fn required_labels(
    db: &DatabaseConnection,
    project: &ProjectId,
) -> anyhow::Result<Vec<String>> {
    let sql = "SELECT required_labels FROM ci_projects WHERE project_id = ?";
    let labels: Option<String> = scalar(db, sql, [project.as_str().into()]).await?;
    labels.map_or(Ok(Vec::new()), |labels| Ok(serde_json::from_str(&labels)?))
}

/// Makes jobs of `project`, also those that wait, go only to runners with all of `labels`. This server's
/// own runner has none.
pub(crate) async fn set_required_labels(
    db: &DatabaseConnection,
    project: &ProjectId,
    labels: &[String],
) -> ApiResult<Vec<String>> {
    let labels = normalize_labels(labels).map_err(|msg| ApiError::bad_request("bad_label", msg))?;
    db.execute_raw(statement(
        "INSERT INTO ci_projects (project_id, required_labels) VALUES (?, ?)
         ON CONFLICT (project_id) DO UPDATE SET required_labels = excluded.required_labels",
        [
            project.as_str().into(),
            serde_json::json!(labels).to_string().into(),
        ],
    ))
    .await?;
    Ok(labels)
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
    if !can_maintain(&state.db, &project.id, viewer.user()).await? {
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
        required_labels: Vec::new(),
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
    let changed = set_runner_enabled(&state.db, &id, None, enabled).await?;
    state.runner_hub.notify_jobs();
    Ok(changed)
}

/// Makes the viewer answer for a runner of all projects, with a new token. See [`take_over_runner`].
#[treat::rpc(browser)]
pub async fn take_over_instance_ci_runner(
    state: &AppState,
    viewer: Extract<SignedIn>,
    id: String,
) -> ApiResult<CreatedCiRunner> {
    require_admin(&viewer.0)?;
    take_over_runner(state, &id, None, viewer.user().id.as_str()).await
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
        required_labels: required_labels(&state.db, &project_id).await?,
        runners,
    })
}

/// Sets the labels that a runner needs for jobs of the project. Gives them as they are stored.
#[treat::rpc(browser)]
pub async fn set_project_ci_labels(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    labels: Vec<String>,
) -> ApiResult<Vec<String>> {
    let project_id = require_project_maintainer(state, &viewer.0, &path).await?;
    let labels = set_required_labels(&state.db, &project_id, &labels).await?;
    state.runner_hub.notify_jobs();
    Ok(labels)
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
    let changed = set_runner_enabled(&state.db, &id, Some(&project_id), enabled).await?;
    state.runner_hub.notify_jobs();
    // Open proposals say whether their checks can run.
    state.live.touch(&path).await;
    Ok(changed)
}

/// Makes the viewer answer for a runner of the project, with a new token. See [`take_over_runner`].
#[treat::rpc(browser)]
pub async fn take_over_project_ci_runner(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    id: String,
) -> ApiResult<CreatedCiRunner> {
    let project_id = require_project_maintainer(state, &viewer.0, &path).await?;
    let taken = take_over_runner(state, &id, Some(&project_id), viewer.user().id.as_str()).await?;
    state.live.touch(&path).await;
    Ok(taken)
}

#[treat::rpc(browser)]
pub async fn delete_project_ci_runner(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    id: String,
) -> ApiResult<bool> {
    let project_id = require_project_maintainer(state, &viewer.0, &path).await?;
    let deleted = delete_runner(&state.db, &id, Some(&project_id)).await?;
    state.live.touch(&path).await;
    Ok(deleted)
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
    /// Lists registered CI runners, those of single projects too.
    List {
        /// Only the runners of the project at this path (`owner/repo`).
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
    let sql = "SELECT id FROM projects WHERE path = ?";
    let id = scalar(db, sql, [path.trim().into()]).await?;
    id.with_context(|| format!("no project {path:?}"))
}

/// The project of the runner `id`, or `None` if it is for all of them.
async fn scope_of(db: &DatabaseConnection, id: &str) -> anyhow::Result<Option<ProjectId>> {
    let sql = "SELECT scope_project_id FROM ci_runners WHERE id = ?";
    let project = scalar(db, sql, [id.into()]).await?;
    project.with_context(|| format!("no runner {id}"))
}

impl CiRunnerSummary {
    /// Whether it gets jobs, or why not.
    pub(crate) fn state(&self) -> &'static str {
        match self.stopped {
            Some(RunnerStop::AccountGone) => "stopped: the account of its owner is gone",
            Some(RunnerStop::Banned) => "stopped: its owner is banned",
            Some(RunnerStop::NotAdmin) => "stopped: its owner is no longer a server admin",
            Some(RunnerStop::NotMaintainer) => "stopped: its owner no longer maintains the project",
            None if !self.enabled => "paused",
            None if self.outdated => "outdated: update shelter-runner",
            None if self.online => "online",
            None => "offline",
        }
    }
}

pub async fn run_cli(storage: Arc<Storage>, args: RunnerArgs) -> anyhow::Result<()> {
    let db = db::for_command(&storage).await?;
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
                SERVER,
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
            let runners = match project.as_deref() {
                Some(path) => {
                    let project = resolve_cli_project(&db, path).await?;
                    list_runners(&db, Some(&project)).await?
                }
                None => {
                    let rest = "ORDER BY r.scope_project_id, r.created_at DESC, r.id DESC";
                    summaries(&db, rest, []).await?
                }
            };
            if runners.is_empty() {
                println!("No CI runners registered.");
            }
            for r in runners {
                println!(
                    "{}  {:?}  [{}]  project={}  owner={}  systems={}  labels={}  active={}/{}  clears={}",
                    r.id,
                    r.name,
                    r.state(),
                    r.scope_project_id.as_deref().unwrap_or("all"),
                    r.owner.as_deref().unwrap_or("-"),
                    r.systems.join(","),
                    if r.labels.is_empty() {
                        "-".to_owned()
                    } else {
                        r.labels.join(",")
                    },
                    r.active_jobs,
                    r.concurrency,
                    r.pending_clears
                );
            }
        }
        RunnerCommand::Enable { id } => {
            let scope = scope_of(&db, &id).await?;
            set_runner_enabled(&db, &id, scope.as_ref(), true).await?;
            println!("Enabled runner {id}");
        }
        RunnerCommand::Disable { id } => {
            let scope = scope_of(&db, &id).await?;
            set_runner_enabled(&db, &id, scope.as_ref(), false).await?;
            println!("Disabled runner {id}");
        }
        RunnerCommand::Revoke { id } => {
            let scope = scope_of(&db, &id).await?;
            delete_runner(&db, &id, scope.as_ref()).await?;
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
            f.dave.user.id.as_str(),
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
        assert!(!has_runner(db, &project_id).await.unwrap());
        // Neither ever connected, so no check of the project ever ran.
        assert!(!checks_configured(db, &project_id).await.unwrap());
    }
}
