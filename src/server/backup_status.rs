//! What server admins see of the [backups of the database](crate::server::database_backups): what is wrong with them,
//! what to look at after a [restore](crate::server::restore), and the questions that only they can answer, whether they
//! have looked and whether they have a copy of `secrets.key`.

use chrono::{DateTime, Utc};
use treat::assets::sqlx;
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};

use crate::AppState;
use crate::server::auth::Admin;
use crate::server::database_backups::{self, Row, overdue, rows};
use crate::server::error::{ApiError, ApiResult};
use crate::server::restore;
use crate::server::storage::{Storage, now_millis};
use crate::server::store_id::TakeOver;

/// How long after a restore admins see what to look at, or longer if none has.
const RECENT: i64 = 30 * 24 * 60 * 60 * 1000;

/// The backups of the database.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct BackupStatus {
    /// What someone has to look at.
    pub problem: Option<String>,
    /// What fails, but not for so long that someone has to look.
    pub failure: Option<BackupFailure>,
    /// The minutes between two. With 0, the server makes none.
    pub minutes: i64,
    /// When the newest one was made.
    pub made_at: Option<DateTime<Utc>>,
    pub newest_bytes: i64,
    /// When a test could restore one, last.
    pub tested_at: Option<DateTime<Utc>>,
    /// How many there are, and the bytes of all.
    pub count: i64,
    pub bytes: i64,
    /// Where they are, as everything that people pushed: a directory, or a bucket.
    pub store: String,
    /// Whether that is a directory, so that all of it dies with the disk.
    pub is_local: bool,
    /// The start of the SHA-256 of `secrets.key`.
    pub key: String,
    /// When an admin said that there is a copy of that key elsewhere.
    pub key_copied_at: Option<DateTime<Utc>>,
    /// The backup that the database came from not long ago.
    pub restored: Option<RestoredBackup>,
}

/// Since when no backup or test succeeds, and why the last one failed.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct BackupFailure {
    pub since: DateTime<Utc>,
    pub why: String,
}

/// What a restore took.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct RestoredBackup {
    pub number: i64,
    /// What people changed after that is lost.
    pub made_at: DateTime<Utc>,
    pub restored_at: DateTime<Utc>,
    /// Whether the store still has all that another backup needs.
    pub is_reversible: bool,
    /// Until an admin has looked, the server deploys, merges and deletes nothing by itself.
    pub held: Option<HeldRestore>,
}

/// What waits until an admin has looked.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct HeldRestore {
    /// Which restore this is.
    pub restore: String,
    /// The projects that are deleted then, as someone wanted before the backup was made.
    pub deletions: Vec<String>,
}

/// What is wrong with the backups of the database, for the start page of a server admin.
pub(crate) async fn problem(storage: &Storage) -> ApiResult<Option<String>> {
    let state = database_backups::state(storage).await?;
    Ok(overdue(&rows(storage).await?, &state, now_millis()))
}

/// The backups of the database, for the settings of a server admin.
#[treat::rpc]
pub async fn backup_status(state: &AppState, _admin: Extract<Admin>) -> ApiResult<BackupStatus> {
    let storage = state.registry.storage();
    let now = now_millis();
    let mut rows = rows(storage).await?;
    let backups = database_backups::state(storage).await?;
    let problem = overdue(&rows, &backups, now);
    let failure = backups.failing_since.zip(backups.error);
    let failure = failure.filter(|_| problem.is_none());
    // Not one that is being made.
    rows.retain(|row| row.bytes.is_some());
    let newest = rows.last();
    let bytes = |row: &Row| row.bytes.unwrap_or_default();
    let key = state.secrets.fingerprint();
    let held = restore::held(storage.pool()).await?;
    let restored = restore::last(storage.pool()).await?;
    let restored =
        restored.filter(|restored| held.is_some() || now - restored.restored_at < RECENT);
    let is_reversible = TakeOver::read(storage.pool()).await?.is_recent(now);
    Ok(BackupStatus {
        failure: failure.map(|(since, why)| BackupFailure {
            since: time(since),
            why,
        }),
        problem,
        minutes: backups.minutes,
        made_at: newest.map(|row| time(row.made_at)),
        newest_bytes: newest.map_or(0, bytes),
        tested_at: rows.iter().filter_map(|row| row.tested_at).max().map(time),
        count: rows.len() as i64,
        bytes: rows.iter().map(bytes).sum(),
        store: storage.files().location(),
        is_local: storage.assets_dir().is_some(),
        key_copied_at: copied_at(storage, &key).await?.map(time),
        key,
        restored: restored.map(|restored| RestoredBackup {
            number: restored.number,
            made_at: time(restored.made_at),
            restored_at: time(restored.restored_at),
            is_reversible,
            held: held.map(|held| HeldRestore {
                restore: held.restore,
                deletions: held.deletions,
            }),
        }),
    })
}

/// The answer that an admin has looked at the restored server.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct RestoreForm {
    /// The restore that the admin saw.
    pub restore: String,
}

/// Lets the restored server deploy, merge and delete by itself again. After another restore, the question comes again.
#[treat::rpc(browser)]
pub async fn confirm_restore(
    state: &AppState,
    admin: Extract<Admin>,
    form: ValidatedForm<RestoreForm>,
) -> ActionResult<()> {
    let released = restore::release(state.registry.storage(), &form.restore).await;
    released.map_err(ApiError::internal)?;
    tracing::info!(user = %admin.user().id, "an admin has looked at the restored server");
    Ok(())
}

/// The answer that there is a copy of `secrets.key`.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct KeyCopyForm {
    /// The start of the SHA-256 of the key that the admin saw.
    pub key: String,
}

/// Writes down that there is a copy of the key. For another key, the question comes again.
#[treat::rpc(browser)]
pub async fn confirm_key_copy(
    state: &AppState,
    _admin: Extract<Admin>,
    form: ValidatedForm<KeyCopyForm>,
) -> ActionResult<()> {
    Ok(note_copy(state.registry.storage(), &form.key).await?)
}

async fn note_copy(storage: &Storage, key: &str) -> ApiResult<()> {
    let mut tx = storage.write_tx().await?;
    sqlx::query(
        "INSERT INTO shelter_backup_state (one, key_copied, key_copied_at) VALUES (1, ?, ?)
         ON CONFLICT DO UPDATE SET key_copied = excluded.key_copied, key_copied_at = excluded.key_copied_at",
    )
    .bind(key)
    .bind(now_millis())
    .execute(&mut *tx)
    .await?;
    Ok(tx.commit().await?)
}

/// When an admin said that there is a copy of the key `key`, in milliseconds since the epoch.
async fn copied_at(storage: &Storage, key: &str) -> ApiResult<Option<i64>> {
    let at = "SELECT key_copied_at FROM shelter_backup_state WHERE key_copied = ?";
    let at = sqlx::query_scalar(at).bind(key);
    Ok(at.fetch_optional(storage.pool()).await?)
}

fn time(at: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(at).unwrap_or_default()
}
