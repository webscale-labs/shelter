//! Shared CI schedules for Hercules `onSchedule` effects (§6) and periodic trunk reproducibility
//! checks (§10).
//!
//! Uses UTC cron-like fields matching Hercules CI's `when` attribute set (`minute`, `hour`,
//! `dayOfWeek`, `dayOfMonth`).
//!
//! Both run the newest commit of `trunk()` whose build passed ([`latest_passed_trunk`]).

use std::collections::BTreeSet;
use std::time::Duration;

use chrono::{DateTime, Datelike as _, TimeZone as _, Timelike as _, Utc};
use jj_lib::object_id::ObjectId as _;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult, TransactionTrait as _};
use serde::{Deserialize, Serialize};
use shelter_effects::meta::{EffectMeta, Trigger};
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci_automation::{FlakeOutput, local_system};
use crate::server::ci_effects::{self, ScheduledEffect, immediate};
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects::can_maintain;
use crate::server::query::statement;
use crate::server::repo::snapshot::ResolveError;
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::typeid::ProjectId;

const SCHEDULER_POLL: Duration = Duration::from_secs(60);

/// Schedule specification matching Hercules CI's `when` attribute set (UTC).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleWhen {
    /// Minute of hour (0..=59). `None` is minute 0.
    #[serde(default)]
    pub minute: Option<Vec<u8>>,
    /// Hour of day (0..=23). `None` matches every hour.
    #[serde(default)]
    pub hour: Option<Vec<u8>>,
    /// Day of week (0 = Sunday .. 6 = Saturday). `None` matches every day.
    #[serde(default)]
    pub day_of_week: Option<Vec<u8>>,
    /// Day of month (1..=31). `None` matches every day.
    #[serde(default)]
    pub day_of_month: Option<Vec<u8>>,
}

impl ScheduleWhen {
    /// Parses a Hercules CI `when` JSON value where each field may be an integer, string weekday
    /// (`"Sun"`, `"Mon"`, ...), or array of them.
    pub fn from_hercules_json(value: &serde_json::Value) -> Option<Self> {
        let obj = value.as_object()?;
        let parse_u8_list = |key: &str, min: u8, max: u8| -> Option<Option<Vec<u8>>> {
            let Some(v) = obj.get(key) else {
                return Some(None);
            };
            if v.is_null() {
                return Some(None);
            }
            let items: Vec<&serde_json::Value> = match v {
                serde_json::Value::Array(arr) => arr.iter().collect(),
                other => vec![other],
            };
            let mut out = BTreeSet::new();
            for item in items {
                let n = item.as_u64().and_then(|n| u8::try_from(n).ok())?;
                if n < min || n > max {
                    return None;
                }
                out.insert(n);
            }
            Some((!out.is_empty()).then(|| out.into_iter().collect()))
        };

        let parse_dow = |key: &str| -> Option<Option<Vec<u8>>> {
            let Some(v) = obj.get(key) else {
                return Some(None);
            };
            if v.is_null() {
                return Some(None);
            }
            let items: Vec<&serde_json::Value> = match v {
                serde_json::Value::Array(arr) => arr.iter().collect(),
                other => vec![other],
            };
            let mut out = BTreeSet::new();
            for item in items {
                let n = if let Some(u) = item.as_u64() {
                    if u == 7 { 0 } else { u8::try_from(u).ok()? }
                } else if let Some(s) = item.as_str() {
                    match s.trim().to_ascii_lowercase().as_str() {
                        "sun" | "sunday" => 0,
                        "mon" | "monday" => 1,
                        "tue" | "tues" | "tuesday" => 2,
                        "wed" | "wednesday" => 3,
                        "thu" | "thur" | "thurs" | "thursday" => 4,
                        "fri" | "friday" => 5,
                        "sat" | "saturday" => 6,
                        _ => return None,
                    }
                } else {
                    return None;
                };
                if n > 6 {
                    return None;
                }
                out.insert(n);
            }
            Some((!out.is_empty()).then(|| out.into_iter().collect()))
        };

        let minute = parse_u8_list("minute", 0, 59)?;
        let hour = parse_u8_list("hour", 0, 23)?;
        let day_of_week = if obj.contains_key("dayOfWeek") {
            parse_dow("dayOfWeek")?
        } else {
            parse_dow("day_of_week")?
        };
        let day_of_month = if obj.contains_key("dayOfMonth") {
            parse_u8_list("dayOfMonth", 1, 31)?
        } else {
            parse_u8_list("day_of_month", 1, 31)?
        };

        Some(Self {
            minute,
            hour,
            day_of_week,
            day_of_month,
        })
    }

    /// Without an hour or a minute, Hercules CI runs a job once at a time of its choice. This picks one
    /// from `seed`, so that a job keeps its time and the jobs of a server spread over the day.
    fn at_stable_time(mut self, seed: &str) -> Self {
        use sha2::Digest as _;
        let hash = sha2::Sha256::digest(seed);
        self.hour.get_or_insert_with(|| vec![hash[0] % 24]);
        self.minute.get_or_insert_with(|| vec![hash[1] % 60]);
        self
    }

    /// Computes the earliest UTC timestamp (epoch millis) strictly after `after_ms` matching this
    /// schedule, searching up to 366 days ahead.
    pub fn next_run_after(&self, after_ms: i64) -> Option<i64> {
        let minutes: Vec<u8> = self.minute.clone().unwrap_or_else(|| vec![0]);
        if minutes.is_empty() || minutes.iter().any(|&m| m > 59) {
            return None;
        }
        if let Some(hours) = &self.hour
            && (hours.is_empty() || hours.iter().any(|&h| h > 23))
        {
            return None;
        }
        if let Some(dows) = &self.day_of_week
            && (dows.is_empty() || dows.iter().any(|&d| d > 6))
        {
            return None;
        }
        if let Some(doms) = &self.day_of_month
            && (doms.is_empty() || doms.iter().any(|&d| d == 0 || d > 31))
        {
            return None;
        }

        // Start at the next whole minute strictly after `after_ms`.
        let next_min_secs = (after_ms.div_euclid(60_000) + 1) * 60;
        let start = Utc.timestamp_opt(next_min_secs, 0).single()?;
        let limit = start + chrono::Duration::days(366);
        let mut cursor = start;

        while cursor <= limit {
            let dow = cursor.weekday().num_days_from_sunday() as u8;
            let dom = cursor.day() as u8;
            let day_ok = self.day_of_week.as_ref().is_none_or(|d| d.contains(&dow))
                && self.day_of_month.as_ref().is_none_or(|d| d.contains(&dom));
            if !day_ok {
                // Jump to 00:00 of next UTC day.
                let next_day = cursor.date_naive().succ_opt()?;
                cursor = Utc.from_utc_datetime(&next_day.and_hms_opt(0, 0, 0)?);
                continue;
            }

            let hr = cursor.hour() as u8;
            let hour_ok = self.hour.as_ref().is_none_or(|h| h.contains(&hr));
            if !hour_ok {
                cursor = (cursor + chrono::Duration::hours(1))
                    .with_minute(0)?
                    .with_second(0)?;
                continue;
            }

            let min = cursor.minute() as u8;
            if let Some(&next_m) = minutes.iter().find(|&&m| m >= min) {
                let target = cursor.with_minute(u32::from(next_m))?.with_second(0)?;
                return Some(target.timestamp_millis());
            }

            cursor = (cursor + chrono::Duration::hours(1))
                .with_minute(0)?
                .with_second(0)?;
        }
        None
    }
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CiScheduleSummary {
    pub id: i64,
    pub kind: String,
    pub target_name: String,
    /// The system of an effect. Reproducibility checks run on every system.
    pub target_system: Option<String>,
    pub enabled: bool,
    pub when_json: String,
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub last_status: Option<String>,
}

const SCHEDULES_DDL: &str = "CREATE TABLE IF NOT EXISTS ci_schedules (
     id INTEGER PRIMARY KEY,
     project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
     kind TEXT NOT NULL CHECK (kind IN ('hercules_effect', 'reproducibility')),
     target_name TEXT NOT NULL,
     target_system TEXT NOT NULL DEFAULT '',
     effect_hosts TEXT,
     effect_timeout_secs INTEGER,
     when_json TEXT NOT NULL,
     enabled INTEGER NOT NULL DEFAULT 1,
     next_run_at INTEGER,
     last_run_at INTEGER,
     last_status TEXT,
     created_at INTEGER NOT NULL,
     updated_at INTEGER NOT NULL,
     UNIQUE (project_id, kind, target_name, target_system)
 )";

/// Creates the shared `ci_schedules` table, or rebuilds one from before schedules had a system: that is
/// part of its unique key, which SQLite cannot change. The next trunk build brings the systems of
/// effects; until then they ran on x86_64.
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(SCHEDULES_DDL, [])).await?;
    let has_system = db
        .query_one_raw(statement(
            "SELECT 1 FROM pragma_table_info('ci_schedules') WHERE name = 'target_system'",
            [],
        ))
        .await?
        .is_some();
    if !has_system {
        let txn = db.begin_with_options(immediate()).await?;
        let columns =
            "id, project_id, kind, target_name, when_json, enabled, next_run_at, last_run_at,
             last_status, created_at, updated_at";
        for sql in [
            "ALTER TABLE ci_schedules RENAME TO ci_schedules_old",
            SCHEDULES_DDL,
            &format!(
                "INSERT INTO ci_schedules ({columns}, target_system)
                 SELECT {columns}, CASE kind WHEN 'hercules_effect' THEN 'x86_64-linux' ELSE '' END
                 FROM ci_schedules_old"
            ),
            "DROP TABLE ci_schedules_old",
        ] {
            txn.execute_raw(statement(sql, [])).await?;
        }
        txn.commit().await?;
    }
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS ci_schedules_due ON ci_schedules (enabled, next_run_at) WHERE enabled = 1",
        [],
    ))
    .await?;
    Ok(())
}

/// Creates or changes the reproducibility schedule of a project.
pub async fn upsert_schedule(
    db: &DatabaseConnection,
    project_id: &ProjectId,
    kind: &str,
    target_name: &str,
    when: &ScheduleWhen,
    enabled: bool,
    now_ms: i64,
) -> Result<(), DbErr> {
    let when_json = serde_json::to_string(when).unwrap_or_else(|_| "{}".into());
    let next_run = if enabled {
        when.next_run_after(now_ms)
    } else {
        None
    };
    db.execute_raw(statement(
        "INSERT INTO ci_schedules
             (project_id, kind, target_name, when_json, enabled, next_run_at, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (project_id, kind, target_name, target_system) DO UPDATE SET
             when_json = excluded.when_json,
             enabled = excluded.enabled,
             next_run_at = CASE
                 WHEN excluded.enabled = 0 THEN NULL
                 WHEN ci_schedules.when_json <> excluded.when_json OR ci_schedules.next_run_at IS NULL THEN excluded.next_run_at
                 ELSE ci_schedules.next_run_at
             END,
             updated_at = excluded.updated_at",
        [
            project_id.as_str().into(),
            kind.into(),
            target_name.into(),
            when_json.into(),
            i64::from(enabled).into(),
            next_run.into(),
            now_ms.into(),
            now_ms.into(),
        ],
    ))
    .await?;
    Ok(())
}

/// What `last_status` says of a schedule whose `when` Shelter does not understand. It never runs.
const INVALID: &str = "invalid_when";

/// Makes the scheduled effects of a project those in `effects`, which trunk's newest build evaluated.
/// Whether a maintainer disabled one stays as it is.
pub(super) async fn sync_effects(
    txn: &impl ConnectionTrait,
    project_id: &ProjectId,
    effects: &[(&FlakeOutput, EffectMeta)],
    now_ms: i64,
) -> Result<(), DbErr> {
    let mut kept = Vec::new();
    for (output, meta) in effects
        .iter()
        .filter(|(_, meta)| meta.trigger == Trigger::Schedule)
    {
        let name = output.name.as_str();
        let system = output.system.as_deref().unwrap_or(local_system());
        kept.push(serde_json::json!([name, system]));
        let raw = meta.when.clone().unwrap_or_else(|| serde_json::json!({}));
        let when = ScheduleWhen::from_hercules_json(&raw)
            .map(|when| when.at_stable_time(&format!("{project_id}:{name}:{system}")));
        let (when_json, next_run, status) = match &when {
            Some(when) => (
                serde_json::to_string(when),
                when.next_run_after(now_ms),
                None,
            ),
            None => (serde_json::to_string(&raw), None, Some(INVALID)),
        };
        txn.execute_raw(statement(
            "INSERT INTO ci_schedules
                 (project_id, kind, target_name, target_system, effect_hosts, effect_timeout_secs,
                  when_json, next_run_at, last_status, created_at, updated_at)
             VALUES (?1, 'hercules_effect', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
             ON CONFLICT (project_id, kind, target_name, target_system) DO UPDATE SET
                 effect_hosts = excluded.effect_hosts,
                 effect_timeout_secs = excluded.effect_timeout_secs,
                 when_json = excluded.when_json,
                 next_run_at = CASE
                     WHEN ci_schedules.enabled = 0 THEN NULL
                     WHEN ci_schedules.when_json <> excluded.when_json OR ci_schedules.next_run_at IS NULL
                         THEN excluded.next_run_at
                     ELSE ci_schedules.next_run_at
                 END,
                 last_status = CASE
                     WHEN excluded.last_status IS NOT NULL THEN excluded.last_status
                     WHEN ci_schedules.last_status = 'invalid_when' THEN NULL
                     ELSE ci_schedules.last_status
                 END,
                 updated_at = excluded.updated_at",
            [
                project_id.as_str().into(),
                name.into(),
                system.into(),
                ci_effects::hosts_json(meta).into(),
                meta.timeout().into(),
                when_json.unwrap_or_else(|_| "{}".into()).into(),
                next_run.into(),
                status.into(),
                now_ms.into(),
            ],
        ))
        .await?;
    }
    txn.execute_raw(statement(
        "DELETE FROM ci_schedules
         WHERE project_id = ? AND kind = 'hercules_effect'
           AND json_array(target_name, target_system) NOT IN (SELECT value FROM json_each(?))",
        [
            project_id.as_str().into(),
            serde_json::Value::from(kept).to_string().into(),
        ],
    ))
    .await?;
    Ok(())
}

/// Lists all CI schedules for a project.
#[treat::rpc(browser)]
pub async fn project_ci_schedules(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<Vec<CiScheduleSummary>> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&project_path).await?;
    let pid = crate::server::proposals::rows::project_id(&project);
    list_for_project(&state.db, &pid).await
}

/// Toggles an existing CI schedule enabled/disabled (maintainers only).
#[treat::rpc(browser)]
pub async fn set_ci_schedule_enabled(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    schedule_id: i64,
    enabled: bool,
) -> ApiResult<Vec<CiScheduleSummary>> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&project_path).await?;
    let pid = crate::server::proposals::rows::project_id(&project);
    if !can_maintain(&state.db, &pid, viewer.user()).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers can manage CI schedules.",
        ));
    }
    let now = now_millis();
    let row = state
        .db
        .query_one_raw(statement(
            "SELECT when_json FROM ci_schedules WHERE id = ? AND project_id = ?",
            [schedule_id.into(), pid.as_str().into()],
        ))
        .await?
        .ok_or_else(|| ApiError::not_found("schedule_not_found", "Schedule not found"))?;
    let when_json: String = row.try_get_by_index(0).unwrap_or_else(|_| "{}".into());
    let next_run = if enabled {
        serde_json::from_str::<ScheduleWhen>(&when_json)
            .ok()
            .and_then(|w| w.next_run_after(now))
    } else {
        None
    };
    state
        .db
        .execute_raw(statement(
            "UPDATE ci_schedules SET enabled = ?, next_run_at = ?, updated_at = ? WHERE id = ? AND project_id = ?",
            [
                i64::from(enabled).into(),
                next_run.into(),
                now.into(),
                schedule_id.into(),
                pid.as_str().into(),
            ],
        ))
        .await?;
    list_for_project(&state.db, &pid).await
}

pub(crate) async fn list_for_project(
    db: &DatabaseConnection,
    project_id: &ProjectId,
) -> ApiResult<Vec<CiScheduleSummary>> {
    #[derive(FromQueryResult)]
    struct Row {
        id: i64,
        kind: String,
        target_name: String,
        target_system: String,
        enabled: i64,
        when_json: String,
        next_run_at: Option<i64>,
        last_run_at: Option<i64>,
        last_status: Option<String>,
    }
    let rows = Row::find_by_statement(statement(
        "SELECT id, kind, target_name, target_system, enabled, when_json, next_run_at, last_run_at, last_status
         FROM ci_schedules WHERE project_id = ? ORDER BY kind, target_name",
        [project_id.as_str().into()],
    ))
    .all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| CiScheduleSummary {
            id: r.id,
            kind: r.kind,
            target_name: r.target_name,
            target_system: Some(r.target_system).filter(|system| !system.is_empty()),
            enabled: r.enabled != 0,
            when_json: r.when_json,
            next_run_at: r.next_run_at.and_then(DateTime::from_timestamp_millis),
            last_run_at: r.last_run_at.and_then(DateTime::from_timestamp_millis),
            last_status: r.last_status,
        })
        .collect())
}

/// Spawns the periodic background task checking `ci_schedules`.
pub fn spawn_scheduler(state: AppState) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SCHEDULER_POLL);
        interval.tick().await;
        loop {
            interval.tick().await;
            if let Err(err) = run_due_schedules(&state, now_millis()).await {
                tracing::warn!(%err, "CI scheduler tick failed");
            }
        }
    });
}

/// The commit of `trunk()`, never of a tag or another ref with the bookmark's name.
pub(crate) async fn trunk_head(state: &AppState, path: &str) -> ApiResult<String> {
    let snapshot = state.registry.snapshot(&parsed(path)?).await?;
    Ok(snapshot.resolve("trunk()").await?.hex())
}

fn parsed(path: &str) -> ApiResult<ProjectPath> {
    ProjectPath::parse(path)
        .ok_or_else(|| ApiError::internal(format!("bad stored project path {path:?}")))
}

/// The newest commit of trunk that passed the trunk builds of all its systems, apart from systems whose
/// last runner is gone. A commit that trunk no
/// longer has, because the bookmark was moved back, does not count.
pub(crate) async fn latest_passed_trunk(
    state: &AppState,
    project: &ProjectId,
    path: &str,
) -> ApiResult<Option<String>> {
    #[derive(FromQueryResult)]
    struct Built {
        commit_id: String,
    }
    // A build that passed and runs again (`ci_automation::run_trunk_checks`) still counts.
    const AGAIN: &str = "(j.effects_ready = 1 AND j.status IN ('queued', 'running')
                          AND j.manifest IS NOT NULL)";
    // The last build of a commit on a system decides.
    let sql = format!(
        "SELECT j.commit_id FROM sandbox_jobs j
         WHERE j.project_id = ? AND j.kind = 'trunk'
           AND j.id = (SELECT max(o.id) FROM sandbox_jobs o
                       WHERE o.project_id = j.project_id AND o.commit_id = j.commit_id
                         AND o.kind = 'trunk' AND o.target_system = j.target_system)
           AND (j.status = 'passed' OR j.effects_ready = 0 OR {AGAIN})
           AND NOT {}
         GROUP BY j.commit_id HAVING min(j.status = 'passed' OR {AGAIN}) = 1
         ORDER BY max(j.id) DESC LIMIT 32",
        super::ci_runners::abandoned(state.ci.is_some())
    );
    let built = Built::find_by_statement(statement(sql, [project.as_str().into()]))
        .all(&state.db)
        .await?;
    let snapshot = state.registry.snapshot(&parsed(path)?).await?;
    for Built { commit_id } in built {
        match snapshot
            .resolve(&format!("::trunk() & commit_id({commit_id})"))
            .await
        {
            Ok(_) => return Ok(Some(commit_id)),
            Err(ResolveError::NotFound(_)) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(None)
}

#[derive(FromQueryResult)]
struct DueRow {
    id: i64,
    project_id: ProjectId,
    path: String,
    default_bookmark: String,
    kind: String,
    target_name: String,
    target_system: String,
    effect_hosts: Option<String>,
    effect_timeout_secs: Option<i32>,
    when_json: String,
    next_run_at: i64,
}

/// Fires all enabled schedules with `next_run_at <= now_ms`. Returns how many fired.
pub async fn run_due_schedules(state: &AppState, now_ms: i64) -> ApiResult<usize> {
    let rows = DueRow::find_by_statement(statement(
        "SELECT s.id, s.project_id, p.path, p.default_bookmark, s.kind, s.target_name, s.target_system,
                s.effect_hosts, s.effect_timeout_secs, s.when_json, s.next_run_at
         FROM ci_schedules s
         JOIN projects p ON p.id = s.project_id
         WHERE s.enabled = 1 AND s.next_run_at IS NOT NULL AND s.next_run_at <= ?",
        [now_ms.into()],
    ))
    .all(&state.db)
    .await?;

    let mut fired = 0usize;
    for row in rows {
        match fire(state, &row, now_ms).await {
            Ok(did) => fired += usize::from(did),
            // One project must not stop the schedules of the others. This one is due again next time.
            Err(error) => {
                tracing::warn!(schedule = row.id, project = row.path, %error, "a CI schedule failed");
            }
        }
    }
    if fired > 0 {
        state.runner_hub.notify_jobs();
    }
    Ok(fired)
}

/// Queues what `row` schedules and sets its next time, both or neither. Gives whether it was still due.
async fn fire(state: &AppState, row: &DueRow, now_ms: i64) -> ApiResult<bool> {
    let commit = latest_passed_trunk(state, &row.project_id, &row.path).await;
    let next_run = serde_json::from_str::<ScheduleWhen>(&row.when_json)
        .ok()
        .and_then(|when| when.next_run_after(now_ms));
    let txn = state.db.begin_with_options(immediate()).await?;
    let claimed = txn
        .execute_raw(statement(
            "UPDATE ci_schedules SET next_run_at = ?, last_run_at = ?, updated_at = ?
             WHERE id = ? AND enabled = 1 AND next_run_at = ?",
            [
                next_run.into(),
                now_ms.into(),
                now_ms.into(),
                row.id.into(),
                row.next_run_at.into(),
            ],
        ))
        .await?;
    if claimed.rows_affected() == 0 {
        return Ok(false);
    }
    let status = match &commit {
        Err(error) => {
            tracing::warn!(schedule = row.id, project = row.path, %error, "cannot read trunk for a CI schedule");
            "error"
        }
        Ok(None) => "no_passed_build",
        Ok(Some(commit)) => match row.kind.as_str() {
            "hercules_effect" => {
                let effects = ci_effects::evaluated_effects(&txn, &row.project_id, commit).await?;
                let evaluated = effects.into_iter().find(|(output, _)| {
                    output.name == row.target_name
                        && output.system.as_deref() == Some(&row.target_system)
                });
                let effect = ScheduledEffect {
                    project: &row.project_id,
                    name: &row.target_name,
                    system: &row.target_system,
                    hosts: row.effect_hosts.clone(),
                    timeout_secs: row.effect_timeout_secs,
                    derivation: evaluated.and_then(|(output, _)| output.derivation),
                };
                let bookmark = &row.default_bookmark;
                if ci_effects::enqueue_scheduled_effect(&txn, effect, bookmark, commit, now_ms)
                    .await?
                {
                    "queued"
                } else {
                    "still_running"
                }
            }
            _ => queue_reproducibility(state, &txn, row, commit, now_ms).await?,
        },
    };
    txn.execute_raw(statement(
        "UPDATE ci_schedules SET last_status = ? WHERE id = ?",
        [status.into(), row.id.into()],
    ))
    .await?;
    txn.commit().await?;
    Ok(true)
}

/// Queues rebuilds of `commit` on every system that has a runner and no rebuild waiting or running.
async fn queue_reproducibility(
    state: &AppState,
    txn: &impl ConnectionTrait,
    row: &DueRow,
    commit: &str,
    now_ms: i64,
) -> Result<&'static str, DbErr> {
    let project = &row.project_id;
    let systems =
        super::ci_runners::eligible_systems_conn(txn, project, state.ci.is_some()).await?;
    if systems.is_empty() {
        return Ok("no_runner");
    }
    let mut queued = false;
    for system in systems {
        let inserted = txn
            .execute_raw(statement(
                "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, bookmark, effect_name, target_system)
                 SELECT ?1, 'reproducibility', ?2, ?3, ?4, ?5, ?6
                 WHERE NOT EXISTS (
                     SELECT 1 FROM sandbox_jobs
                     WHERE project_id = ?1 AND kind = 'reproducibility' AND target_system = ?6
                       AND status IN ('queued', 'running'))",
                [
                    project.as_str().into(),
                    format!("repro:{now_ms}:{}:{system}", row.target_name).into(),
                    commit.into(),
                    row.default_bookmark.as_str().into(),
                    row.target_name.as_str().into(),
                    system.into(),
                ],
            ))
            .await?;
        queued |= inserted.rows_affected() > 0;
    }
    Ok(if queued { "queued" } else { "still_running" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hercules_when_and_computes_next_utc_run() {
        let json = serde_json::json!({
            "minute": 30,
            "hour": [2, 14],
            "dayOfWeek": ["Mon", "Thu"]
        });
        let when = ScheduleWhen::from_hercules_json(&json).unwrap();
        assert_eq!(when.minute, Some(vec![30]));
        assert_eq!(when.hour, Some(vec![2, 14]));
        assert_eq!(when.day_of_week, Some(vec![1, 4]));

        // 2026-12-28 is Monday. At 2026-12-28T02:30:00Z, next run must be 14:30:00Z same day.
        let mon_0230 = Utc
            .with_ymd_and_hms(2026, 12, 28, 2, 30, 0)
            .unwrap()
            .timestamp_millis();
        let next = when.next_run_after(mon_0230).unwrap();
        let expected = Utc
            .with_ymd_and_hms(2026, 12, 28, 14, 30, 0)
            .unwrap()
            .timestamp_millis();
        assert_eq!(next, expected);

        // After Monday 14:30, next run must be Thursday 2026-12-31T02:30:00Z.
        let next2 = when.next_run_after(expected).unwrap();
        let expected2 = Utc
            .with_ymd_and_hms(2026, 12, 31, 2, 30, 0)
            .unwrap()
            .timestamp_millis();
        assert_eq!(next2, expected2);
    }

    #[test]
    fn rejects_out_of_range_when_fields() {
        assert!(ScheduleWhen::from_hercules_json(&serde_json::json!({ "minute": 60 })).is_none());
        assert!(ScheduleWhen::from_hercules_json(&serde_json::json!({ "hour": 24 })).is_none());
        assert!(
            ScheduleWhen::from_hercules_json(&serde_json::json!({ "dayOfWeek": "Funday" }))
                .is_none()
        );
        assert!(
            ScheduleWhen::from_hercules_json(&serde_json::json!({ "dayOfMonth": 0 })).is_none()
        );
    }

    use shelter_proto::pb;

    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::{force, push_request, update};

    fn effect(name: &str, when: serde_json::Value) -> (FlakeOutput, EffectMeta) {
        let fingerprint = serde_json::json!({ "trigger": "schedule", "when": when }).to_string();
        let meta = EffectMeta::parse(Some(&fingerprint)).unwrap();
        let output = FlakeOutput {
            kind: "effects".into(),
            system: Some("aarch64-linux".into()),
            name: name.into(),
            derivation: Some(format!("/nix/store/{}-e.drv", "0".repeat(32))),
            fingerprint: Some(fingerprint),
            error: None,
            cached_store_path: None,
            cached_nar_size: None,
            closure_size: None,
            closure_paths: None,
            cache_error: None,
        };
        (output, meta)
    }

    async fn sync(f: &ProjectFixture, project: &ProjectId, effects: &[(FlakeOutput, EffectMeta)]) {
        let effects: Vec<_> = effects
            .iter()
            .map(|(output, meta)| (output, meta.clone()))
            .collect();
        sync_effects(&f.state.db, project, &effects, 0)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_schedule_runs_the_last_built_commit_of_trunk_whatever_tags_are_called() {
        let f = ProjectFixture::new("alice/nightly").await;
        let project = rows::project_id(&*f.project().await);
        let mut objects = Objects::new();
        let tree = objects.tree(&[("flake.nix", b"{ }")]);
        let built = objects.commit(1, &[], &tree, "built");
        let failed = objects.commit(2, &[&built], &tree, "failed");
        f.push(objects, vec![update("main", None, Some(&failed))])
            .await;
        // Bob may only read, and pushes a tag with the bookmark's name.
        let mut objects = Objects::new();
        let tree = objects.tree(&[("flake.nix", b"{ evil }")]);
        let evil = objects.commit(3, &[], &tree, "evil");
        let mut push = push_request(objects.finish(), Vec::new());
        push.tags = vec![update("main", None, Some(&evil))];
        assert!(f.push_as(&f.bob, push).await.accepted);

        // The pushes queued these builds; now they end.
        let end = async |commit: &[u8], status: &str| {
            let update = statement(
                "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status) VALUES (?, 'trunk', ?, ?, ?)
                 ON CONFLICT DO NOTHING",
                [project.as_str().into(), format!("t{}", commit[0]).into(), hex::encode(commit).into(), status.into()],
            );
            f.state.db.execute_raw(update).await.unwrap();
        };
        let clear = statement("DELETE FROM sandbox_jobs", []);
        f.state.db.execute_raw(clear).await.unwrap();
        end(&built, "passed").await;
        end(&failed, "failed").await;
        end(&evil, "passed").await;

        sync(
            &f,
            &project,
            &[effect("schedule.nightly", serde_json::json!({}))],
        )
        .await;
        let year = 400 * 24 * 3600 * 1000;
        assert_eq!(run_due_schedules(&f.state, year).await.unwrap(), 1);
        // It is due once: nothing runs twice.
        assert_eq!(run_due_schedules(&f.state, year).await.unwrap(), 0);
        let job = f.state.db.query_one_raw(statement(
            "SELECT commit_id, target_system, effect_trigger FROM sandbox_jobs WHERE kind = 'effect'",
            [],
        ));
        let job = job.await.unwrap().unwrap();
        let column = |index| job.try_get_by_index::<String>(index).unwrap();
        assert_eq!(
            (column(0), &*column(1), &*column(2)),
            (hex::encode(&built), "aarch64-linux", "schedule")
        );

        // While that run waits, the next time of the schedule adds none.
        assert_eq!(run_due_schedules(&f.state, 2 * year).await.unwrap(), 1);
        let row = &list_for_project(&f.state.db, &project).await.unwrap()[0];
        assert_eq!(row.last_status.as_deref(), Some("still_running"));

        // Trunk moved back to before the built commit: that one no longer counts.
        let mut objects = Objects::new();
        let tree = objects.tree(&[("flake.nix", b"{ new }")]);
        let new = objects.commit(4, &[], &tree, "new");
        f.push(objects, vec![force("main", &new)]).await;
        assert_eq!(
            latest_passed_trunk(&f.state, &project, f.path)
                .await
                .unwrap(),
            None
        );
        assert_eq!(f.target(pb::RefKind::Tag, "main").await, Some(evil));
    }

    #[tokio::test]
    async fn a_new_build_keeps_a_disabled_schedule_disabled_and_drops_removed_ones() {
        let f = ProjectFixture::new("alice/sync").await;
        let project = rows::project_id(&*f.project().await);
        let daily = serde_json::json!({ "hour": 3, "minute": 0 });
        sync(
            &f,
            &project,
            &[
                effect("schedule.a", daily.clone()),
                effect("schedule.b", daily.clone()),
            ],
        )
        .await;
        f.state
            .db
            .execute_raw(statement(
                "UPDATE ci_schedules SET enabled = 0, next_run_at = NULL WHERE target_name = 'schedule.a'",
                [],
            ))
            .await
            .unwrap();

        let broken = serde_json::json!({ "hour": 99 });
        sync(
            &f,
            &project,
            &[effect("schedule.a", daily), effect("schedule.c", broken)],
        )
        .await;
        let rows = list_for_project(&f.state.db, &project).await.unwrap();
        let rows: Vec<_> = rows
            .iter()
            .map(|row| {
                (
                    &*row.target_name,
                    row.enabled,
                    row.next_run_at.is_some(),
                    row.last_status.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("schedule.a", false, false, None),
                ("schedule.c", true, false, Some(INVALID))
            ]
        );
    }

    #[test]
    fn a_schedule_without_an_hour_runs_once_a_day_at_the_same_time() {
        let when = ScheduleWhen::from_hercules_json(&serde_json::json!({}))
            .unwrap()
            .at_stable_time("a");
        let first = when.next_run_after(0).unwrap();
        assert_eq!(when.next_run_after(first), Some(first + 24 * 3600 * 1000));
        assert_eq!(when, ScheduleWhen::default().at_stable_time("a"));
    }

    #[tokio::test]
    async fn an_old_table_keeps_its_schedules() {
        let f = ProjectFixture::new("alice/upgrade").await;
        let project = rows::project_id(&*f.project().await);
        for sql in [
            "DROP TABLE ci_schedules",
            "CREATE TABLE ci_schedules (
                 id INTEGER PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
                 kind TEXT NOT NULL, target_name TEXT NOT NULL, when_json TEXT NOT NULL,
                 enabled INTEGER NOT NULL DEFAULT 1, next_run_at INTEGER, last_run_at INTEGER, last_status TEXT,
                 created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                 UNIQUE (project_id, kind, target_name))",
        ] {
            f.state.db.execute_raw(statement(sql, [])).await.unwrap();
        }
        f.state
            .db
            .execute_raw(statement(
                "INSERT INTO ci_schedules (project_id, kind, target_name, when_json, enabled, created_at, updated_at)
                 VALUES (?, 'hercules_effect', 'schedule.a', '{}', 0, 1, 1)",
                [project.as_str().into()],
            ))
            .await
            .unwrap();
        for _ in 0..2 {
            sync_schema(&f.state.db).await.unwrap();
        }
        let rows = list_for_project(&f.state.db, &project).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].enabled, rows[0].target_system.as_deref()),
            (false, Some("x86_64-linux"))
        );
    }
}
