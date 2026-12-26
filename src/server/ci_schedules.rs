//! Shared CI schedules for Hercules `onSchedule` effects (§6) and periodic trunk reproducibility
//! checks (§10).
//!
//! Uses UTC cron-like fields matching Hercules CI's `when` attribute set (`minute`, `hour`,
//! `dayOfWeek`, `dayOfMonth`).

use std::collections::BTreeSet;
use std::time::Duration;

use chrono::{DateTime, Datelike as _, TimeZone as _, Timelike as _, Utc};
use jj_lib::object_id::ObjectId as _;
use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbErr, FromQueryResult};
use serde::{Deserialize, Serialize};
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects::can_maintain;
use crate::server::query::statement;
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::typeid::ProjectId;

const SCHEDULER_POLL: Duration = Duration::from_secs(60);

/// Schedule specification matching Hercules CI's `when` attribute set (UTC).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleWhen {
    /// Minute of hour (0..=59). `None` defaults to `[0]` when `hour` is set, or every hour at `:00`.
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
    pub enabled: bool,
    pub when_json: String,
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub last_status: Option<String>,
}

/// Creates the shared `ci_schedules` table if it does not exist.
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS ci_schedules (
             id INTEGER PRIMARY KEY,
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             kind TEXT NOT NULL CHECK (kind IN ('hercules_effect', 'reproducibility')),
             target_name TEXT NOT NULL,
             when_json TEXT NOT NULL,
             enabled INTEGER NOT NULL DEFAULT 1,
             next_run_at INTEGER,
             last_run_at INTEGER,
             last_status TEXT,
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL,
             UNIQUE (project_id, kind, target_name)
         )",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS ci_schedules_due ON ci_schedules (enabled, next_run_at) WHERE enabled = 1",
        [],
    ))
    .await?;
    Ok(())
}

/// Upserts a CI schedule row (used both for Hercules `onSchedule` discovery and reproducibility
/// opt-in).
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
         ON CONFLICT (project_id, kind, target_name) DO UPDATE SET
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
        enabled: i64,
        when_json: String,
        next_run_at: Option<i64>,
        last_run_at: Option<i64>,
        last_status: Option<String>,
    }
    let rows = Row::find_by_statement(statement(
        "SELECT id, kind, target_name, enabled, when_json, next_run_at, last_run_at, last_status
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

/// Fires all enabled schedules with `next_run_at <= now_ms`. Returns how many fired.
pub async fn run_due_schedules(state: &AppState, now_ms: i64) -> ApiResult<usize> {
    #[derive(FromQueryResult)]
    struct DueRow {
        id: i64,
        project_id: ProjectId,
        path: String,
        default_bookmark: String,
        kind: String,
        target_name: String,
        when_json: String,
    }
    let rows = DueRow::find_by_statement(statement(
        "SELECT s.id, s.project_id, p.path, p.default_bookmark, s.kind, s.target_name, s.when_json
         FROM ci_schedules s
         JOIN projects p ON p.id = s.project_id
         WHERE s.enabled = 1 AND s.next_run_at IS NOT NULL AND s.next_run_at <= ?",
        [now_ms.into()],
    ))
    .all(&state.db)
    .await?;

    let mut fired = 0usize;
    for row in rows {
        let next_run = serde_json::from_str::<ScheduleWhen>(&row.when_json)
            .ok()
            .and_then(|w| w.next_run_after(now_ms));
        let _ = state
            .db
            .execute_raw(statement(
                "UPDATE ci_schedules SET next_run_at = ?, last_run_at = ?, updated_at = ? WHERE id = ?",
                [
                    next_run.into(),
                    now_ms.into(),
                    now_ms.into(),
                    row.id.into(),
                ],
            ))
            .await;

        let Some(project_path) = ProjectPath::parse(&row.path) else {
            continue;
        };
        let Ok(snapshot) = state.registry.snapshot(&project_path).await else {
            continue;
        };
        let Ok(head_id) = snapshot.resolve(&row.default_bookmark).await else {
            continue;
        };
        let head_hex = hex::encode(head_id.as_bytes());

        let status = match row.kind.as_str() {
            "hercules_effect" => {
                match super::ci_effects::enqueue_scheduled_effect(
                    state,
                    &row.project_id,
                    &row.default_bookmark,
                    &head_hex,
                    &row.target_name,
                    now_ms,
                )
                .await
                {
                    Ok(true) => "queued",
                    Ok(false) => "skipped",
                    Err(_) => "error",
                }
            }
            "reproducibility" => {
                let job_key = format!("repro:{now_ms}:{}", row.target_name);
                match state
                    .db
                    .execute_raw(statement(
                        "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, bookmark, effect_name, target_system)
                         SELECT ?, 'reproducibility', ?, ?, ?, ?, 'x86_64-linux'
                         WHERE NOT EXISTS (
                             SELECT 1 FROM sandbox_jobs
                             WHERE project_id = ? AND kind = 'reproducibility' AND status IN ('queued', 'running')
                         )",
                        [
                            row.project_id.as_str().into(),
                            job_key.into(),
                            head_hex.as_str().into(),
                            row.default_bookmark.as_str().into(),
                            row.target_name.as_str().into(),
                            row.project_id.as_str().into(),
                        ],
                    ))
                    .await
                {
                    Ok(res) if res.rows_affected() > 0 => {
                        state.runner_hub.notify_jobs();
                        "queued"
                    }
                    Ok(_) => "skipped",
                    Err(_) => "error",
                }
            }
            _ => "error",
        };

        let _ = state
            .db
            .execute_raw(statement(
                "UPDATE ci_schedules SET last_status = ? WHERE id = ?",
                [status.into(), row.id.into()],
            ))
            .await;
        fired += 1;
    }
    Ok(fired)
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
}
