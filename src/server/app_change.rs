//! Changes of the data of a project's production app: a rollback with or without its data, and a restore. And the
//! tests of backups, which start the app on one.
//!
//! All go the same way ([`change`]): get the data, try the version on a copy of it, wait until nobody uses the
//! disk, back up what is there, and switch the disk and the version in one transaction. Whenever the server ends,
//! the old version has the old data or the new one the new data, and nothing is lost that was there. A deploy tries
//! its version in the same way ([`Apps::try_out`]), and its first start makes the backup.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveModelTrait as _, ConnectionTrait, DatabaseConnection, IntoActiveModel as _};
use sea_orm::{ColumnTrait as _, DbErr, EntityTrait as _, QueryFilter as _, QueryOrder as _, Set};
use serde::Deserialize;
use treat::extract::Extract;

use crate::AppState;
use crate::server::app_access::Version;
use crate::server::app_backups::Broken;
use crate::server::app_data::{self, Disks, Sending, copy_to, new_disk_name, place, remove};
use crate::server::auth::{self, SignedIn};
use crate::server::ci_cache::blocking;
use crate::server::db::write_txn;
use crate::server::entities::{project, project_app_backup, project_app_data, user};
use crate::server::enums::BackupKind;
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects;
use crate::server::proposals::merge::uninterrupted;
use crate::server::query::scalar;
use crate::server::secrets::{self, DataChange};
use crate::server::site_apps::{Apps, Closure, Deployed, NO_SPACE, Trial, TrialDisk, Tried};
use crate::server::sites;
use crate::server::storage;
use crate::server::typeid::{ProjectAppBackupId, ProjectId, UserId};

/// How often the newest backup of an app is tested.
const TEST_EVERY: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long the app that runs may take to give the disk back, with its open requests.
const DISK_WAIT: Duration = Duration::from_secs(90);

/// How long the backups of deleted data stay.
const BACKUPS_KEPT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

const NO_PLACE: &str =
    "All places for apps are taken, so it could not be tried. Try again soon, or without a try.";
/// The error itself can name files of the server.
const NOT_STORED: &str = "It could not be stored so far. The log of the server says why.";
const BUSY: &str = "The data of the app is being changed already.";
const MOVED_ON: &str = "Production changed meanwhile. Look at it and try again.";
const UNREADABLE: &str = "The backup can't be read. The log of the server says why.";
const NOT_READ: &str =
    "The backup could not be read at the moment. Try again. The log of the server says why.";
const FULL: &str = "The disk of this server is full, so the backup could not be unpacked.";
const NO_BEFORE: &str = "There is no backup of the data from just before a newer version got it. Roll back with the data \
                         of today, or restore a backup from the list.";

/// What a change does, for people.
const READS: &str = "Reading the backup.";
const TRIES: &str = "Trying the version on a copy of the data.";
const STOPS: &str = "Stopping the app to change its data.";
const SAVES: &str = "Backing up the data that is replaced.";
const DELETES: &str = "Deleting the data, after a last backup.";
const NOT_NOW: &str =
    "The data could not be copied at the moment. Try again when nobody uses the app.";
const STILL_STORES: &str =
    "The app still stores its data on the disk of this server. Try again once it has stopped.";

/// What happens to the data in a rollback.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RollBackData {
    /// The older version gets the data of today.
    #[default]
    Keep,
    /// It gets what it had when a newer version took over.
    Before,
}

/// A change of the version or data of production.
pub(crate) struct Change {
    pub project: project::Model,
    /// The version that has the data afterwards. `None` if none is online that stores data.
    pub version: Option<Deployed>,
    /// Someone who puts the version online, which isn't there yet.
    pub puts_online: Option<user::Model>,
    /// Where new data comes from. Without it, that of today stays.
    pub backup: Option<project_app_backup::Model>,
    /// The data of today only counts if no other version had it since the one that goes online.
    pub own_data: bool,
    pub untried: bool,
    /// Who does it.
    pub by: UserId,
}

fn refused(code: &'static str, why: impl Into<String>) -> ApiError {
    ApiError::conflict(code, why.into())
}

/// Does `change` in a task of its own, so that it doesn't stop halfway if the caller leaves.
pub(crate) async fn start(state: &AppState, change: Change) -> ApiResult<()> {
    let state = state.clone();
    let working = state.background.working();
    uninterrupted(async move {
        let _working = working;
        self::change(&state, change).await
    })
    .await
}

/// Does `change`. Until its transaction, everything stays as it was.
pub(crate) async fn change(state: &AppState, change: Change) -> ApiResult<()> {
    let (apps, disks) = with_disks(state).await?;
    let id = change.project.id.storage_id();
    let _changing = (disks.try_change(id)).ok_or_else(|| refused("ci_busy", BUSY))?;
    let _said = Said(disks, id);
    let was_online = online(&state.db, &change.project.id).await?;
    if let Some(backup) = &change.backup {
        // Before the work. The transaction looks again.
        let old = project_app_data::Entity::find_by_id(change.project.id.clone());
        let old = old.one(&state.db).await?;
        has_room(disks, &state.db, &change.project.id, old.as_ref(), backup).await?;
        disks.say(id, Some(READS));
    }
    let new = match &change.backup {
        Some(backup) => {
            let new = disks.backups.unpack(backup).await;
            Some(new.map_err(|error| not_unpacked(backup, &error))?)
        }
        None => None,
    };
    disks.step("unpacked").await;
    if let Some(version) = change.version.as_ref().filter(|_| !change.untried) {
        disks.say(id, Some(TRIES));
        let disk = match (&new, &change.backup) {
            (Some(new), Some(backup)) => {
                let has_space = disks.backups.has_space(new, false).await;
                if !has_space.map_err(ApiError::internal)? {
                    return Err(refused("app_does_not_start", NO_SPACE));
                }
                let to = disks.unfinished(&change.project.id)?;
                let copied = copy_to(std::fs::File::open(new)?, to).await;
                let size_mib = u32::try_from(backup.disk_mib).map_err(ApiError::internal)?;
                Ok(TrialDisk {
                    path: copied.map_err(ApiError::internal)?,
                    size_mib,
                    is_new: false,
                })
            }
            _ => apps.copy_for_trial(&change.project.id).await,
        };
        let disk = disk.map_err(|why| refused("app_does_not_start", why))?;
        let tried = apps.run_trial(trial_of(version, disk, false)).await;
        match tried {
            Tried::Healthy => {}
            // As with a deploy. Its first start makes a backup.
            Tried::NoPlace if new.is_none() => {
                tracing::info!(project = %change.project.id, "a rollback goes online untried, as it got no place");
            }
            Tried::NoPlace => return Err(refused("app_does_not_start", NO_PLACE)),
            Tried::Failed(why) | Tried::Stopped(why) => {
                return Err(refused("app_does_not_start", why));
            }
        }
    }
    disks.step("tried").await;
    let Some(new) = new else {
        // As with a deploy, the first start of the version makes the backup.
        // With the disk, so that no other version starts between the look and the switch.
        let _lease = match change.own_data {
            true => {
                still_own(&state.db, &change).await?;
                let leased = tokio::time::timeout(DISK_WAIT, disks.lease_production(id)).await;
                Some(leased.map_err(|_| refused("ci_busy", STILL_STORES))?)
            }
            false => None,
        };
        let txn = write_txn(&state.db).await?;
        if change.own_data {
            still_own(&txn, &change).await?;
        }
        switch_version(state, &txn, &change, was_online).await?;
        return Ok(txn.commit().await?);
    };
    disks.say(id, Some(STOPS));
    apps.retire_production(id);
    let leased = tokio::time::timeout(DISK_WAIT, disks.lease_production(id)).await;
    let lease = leased.map_err(|_| refused("ci_busy", STILL_STORES))?;
    disks.step("stopped").await;
    let rows = project_app_data::Entity::find_by_id(change.project.id.clone());
    let old = rows.one(&state.db).await?;
    let dir = disks.dir_of(&change.project.id);
    let old_disk = old.as_ref().map(|old| dir.join(&old.disk));
    if let (Some(old), Some(disk)) = (&old, &old_disk)
        && disk.try_exists()?
    {
        disks.say(id, Some(SAVES));
        back_up_last(disks, old, BackupKind::Replaced).await?;
    }
    disks.step("backed up").await;
    let name = new_disk_name();
    let to = dir.join(&name);
    let placed = blocking(move || place(new, &to)).await;
    placed.map_err(ApiError::internal)?;
    disks.step("placed").await;
    let backup = change.backup.as_ref().expect("new data comes from one");
    let txn = write_txn(&state.db).await?;
    switch_version(state, &txn, &change, was_online).await?;
    // Someone may have made it larger meanwhile.
    let old = project_app_data::Entity::find_by_id(change.project.id.clone());
    let old = old.one(&txn).await?;
    has_room(disks, &txn, &change.project.id, old.as_ref(), backup).await?;
    // As if the version had stored it: only another one needs a backup of it, which [`before`] finds then.
    let version = change.version.as_ref().map(|version| version.id);
    let commit = "SELECT commit_id FROM site_deployments WHERE id = ?";
    let commit: Option<String> = scalar(&txn, commit, [version.into()]).await?;
    let commit = commit.or(backup.commit_id.clone());
    match old {
        Some(old) => {
            // The disk grows again with the next start, if the backup is of a smaller one.
            let size_mib = old.size_mib.max(backup.disk_mib);
            let mut row = old.into_active_model();
            row.disk = Set(name);
            row.made_from = Set(Some(backup.id.clone()));
            row.size_mib = Set(size_mib);
            row.last_deployment = Set(version);
            row.last_commit = Set(commit);
            row.has_started = Set(true);
            row.update(&txn).await?;
        }
        None => {
            let row = project_app_data::ActiveModel {
                project_id: Set(change.project.id.clone()),
                disk: Set(name),
                made_from: Set(Some(backup.id.clone())),
                size_mib: Set(backup.disk_mib),
                last_deployment: Set(version),
                last_commit: Set(commit),
                has_started: Set(true),
                created_at: Set(Utc::now()),
                ..Default::default()
            };
            let inserted = project_app_data::Entity::insert(row).exec_without_returning(&txn);
            inserted.await?;
        }
    }
    // Whoever deleted the data and takes it back keeps the backups, too.
    let kept = project_app_backup::Entity::update_many()
        .col_expr(
            project_app_backup::Column::ExpiresAt,
            Expr::value(None::<DateTime<Utc>>),
        )
        .filter(project_app_backup::Column::ProjectId.eq(change.project.id.clone()));
    kept.exec(&txn).await?;
    let project = &change.project.id;
    secrets::record_data(
        &txn,
        project,
        DataChange::Restored,
        Some(backup),
        &change.by,
    )
    .await?;
    // If this fails, the row may name the new disk or the old one, so neither goes.
    txn.commit().await?;
    disks.step("switched").await;
    if let Some(old_disk) = old_disk {
        // Its copy is safe. If this fails, it is a file that no row names.
        if let Err(error) = blocking(move || remove(&old_disk)).await {
            tracing::warn!("could not delete a disk that was replaced: {error:#}");
        }
    }
    disks.step("removed").await;
    drop(lease);
    if let Some(version) = &change.version {
        // Ends the pause after a start that failed with the old data.
        apps.restart(version.id);
    }
    Ok(())
}

/// Until it is dropped, someone can see what a change does.
struct Said<'a>(&'a Disks, storage::ProjectId);

impl Drop for Said<'_> {
    fn drop(&mut self) {
        self.0.say(self.1, None);
    }
}

/// Fails unless the data in `backup` fits into the budget in place of `old`.
async fn has_room(
    disks: &Disks,
    db: &impl ConnectionTrait,
    project: &ProjectId,
    old: Option<&project_app_data::Model>,
    backup: &project_app_backup::Model,
) -> ApiResult<()> {
    let more = backup.disk_mib - old.map_or(0, |old| old.size_mib);
    if more > 0 && !disks.can_promise(db, project, more).await? {
        return Err(refused("no_app_data", app_data::NO_ROOM));
    }
    Ok(())
}

fn not_unpacked(backup: &project_app_backup::Model, error: &anyhow::Error) -> ApiError {
    tracing::error!(id = %backup.id, "could not read a backup: {error:#}");
    let is_full = |error: &std::io::Error| error.kind() == std::io::ErrorKind::StorageFull;
    if error.is::<Broken>() {
        return refused("unreadable_backup", UNREADABLE);
    }
    match error
        .chain()
        .any(|error| error.downcast_ref().is_some_and(is_full))
    {
        true => refused("no_space", FULL),
        false => refused("backup_not_read", NOT_READ),
    }
}

/// Fails if another version than the one of `change` had the data last.
async fn still_own(db: &impl ConnectionTrait, change: &Change) -> ApiResult<()> {
    let data = project_app_data::Entity::find_by_id(change.project.id.clone());
    let has = data.one(db).await?.and_then(|data| data.last_deployment);
    match has == change.version.as_ref().map(|version| version.id) {
        true => Ok(()),
        false => Err(refused("stale_state", MOVED_ON)),
    }
}

/// Fails if `user` lost the role or the account since the request began, which can be minutes ago.
async fn still_maintains(
    db: &impl ConnectionTrait,
    project: &ProjectId,
    user: &UserId,
) -> ApiResult<()> {
    let user = user::Entity::find_by_id(user.clone()).filter(auth::not_banned());
    if let Some(user) = user.one(db).await?
        && projects::can_maintain(db, project, &user).await?
    {
        return Ok(());
    }
    Err(ApiError::forbidden(
        "Only project maintainers can change the data of its app.",
    ))
}

/// The deployment of production that is online.
async fn online(db: &impl ConnectionTrait, project: &ProjectId) -> Result<Option<i64>, DbErr> {
    let sql =
        "SELECT active_id FROM site_environments WHERE project_id = ? AND proposal_id IS NULL";
    let online: Option<Option<i64>> = scalar(db, sql, [project.as_str().into()]).await?;
    Ok(online.flatten())
}

/// Puts the version of `change` online, if that is what it does. Fails if something is in the way by now.
async fn switch_version(
    state: &AppState,
    txn: &impl ConnectionTrait,
    change: &Change,
    was_online: Option<i64>,
) -> ApiResult<()> {
    still_maintains(txn, &change.project.id, &change.by).await?;
    match (&change.version, &change.puts_online) {
        (Some(version), Some(user)) => {
            if online(txn, &change.project.id).await? != was_online {
                return Err(refused("stale_state", MOVED_ON));
            }
            let target = sites::may_roll_back(state, txn, user, &change.project.id, version.id);
            let target = target.await?;
            Ok(sites::put_online(txn, target.environment, version.id).await?)
        }
        (version, _) => {
            // It was tried with another version than the one that would start.
            let online = sites::production_app(txn, &change.project.id, None).await?;
            let online = online
                .filter(|online| online.app.data)
                .map(|online| online.id);
            if online != version.as_ref().map(|version| version.id) {
                return Err(refused("stale_state", MOVED_ON));
            }
            Ok(())
        }
    }
}

fn trial_of(version: &Deployed, disk: TrialDisk, is_test: bool) -> Trial {
    Trial {
        project: version.project,
        version: Version::Trial {
            id: version.id,
            online: is_test,
        },
        app: version.app.clone(),
        package: version.package.clone(),
        closure: Closure::Stored {
            project: version.project,
            nar_id: version.nar_id.clone(),
        },
        disk: Some(disk),
        is_test,
    }
}

/// Starts the version of each app that is online on its newest backup, once a week, if there is a place that nobody
/// needs. Each backup once for each version, so that an app that sleeps doesn't send the same again.
pub(crate) async fn test_backups(apps: &Apps) -> anyhow::Result<()> {
    let Some(disks) = apps.disks() else {
        return Ok(());
    };
    for data in project_app_data::Entity::find().all(disks.db()).await? {
        let version = sites::production_app(disks.db(), &data.project_id, None).await?;
        let Some(version) = version.filter(|version| version.app.data) else {
            continue;
        };
        let backups = project_app_backup::Entity::find()
            .filter(project_app_backup::Column::ProjectId.eq(data.project_id.clone()))
            .filter(project_app_backup::Column::VerifiedAt.is_not_null())
            .order_by_desc(project_app_backup::Column::CreatedAt);
        let backups = backups.all(disks.db()).await?;
        let last = backups.iter().filter_map(|backup| backup.tested_at).max();
        let is_due =
            last.is_none_or(|last| (Utc::now() - last).to_std().unwrap_or_default() >= TEST_EVERY);
        let Some(newest) = backups.into_iter().next().filter(|_| is_due) else {
            continue;
        };
        if newest.tested_deployment == Some(version.id) {
            continue;
        }
        // Before all of it is read, which takes long and can cost money.
        if !apps.has_place_for_test(version.project) {
            return Ok(());
        }
        let disk = match disks.backups.unpack(&newest).await {
            Ok(path) => {
                let size_mib = u32::try_from(newest.disk_mib)?;
                TrialDisk {
                    path,
                    size_mib,
                    is_new: false,
                }
            }
            Err(error) if !error.is::<Broken>() => {
                tracing::warn!(project = %data.project_id, "could not read a backup for a test: {error:#}");
                continue;
            }
            Err(error) => {
                tracing::error!(project = %data.project_id, "a backup can't be read: {error:#}");
                let why = "It can't be read. The log of the server says why.";
                note_test(disks.db(), newest, version.id, Some(why.to_owned())).await?;
                continue;
            }
        };
        match apps.run_trial(trial_of(&version, disk, true)).await {
            Tried::Healthy => note_test(disks.db(), newest, version.id, None).await?,
            Tried::Failed(why) => {
                tracing::warn!(project = %data.project_id, "the app doesn't start on its newest backup: {why}");
                note_test(disks.db(), newest, version.id, Some(why)).await?;
            }
            // That says nothing about the backup.
            Tried::NoPlace | Tried::Stopped(_) => {}
        }
    }
    Ok(())
}

async fn note_test(
    db: &DatabaseConnection,
    backup: project_app_backup::Model,
    version: i64,
    error: Option<String>,
) -> Result<(), DbErr> {
    let mut row = backup.into_active_model();
    row.tested_at = Set(Some(Utc::now()));
    row.tested_deployment = Set(Some(version));
    row.test_error = Set(error);
    match row.update(db).await {
        // A newer one replaced it meanwhile.
        Err(DbErr::RecordNotUpdated) => Ok(()),
        noted => noted.map(drop),
    }
}

/// A backup of the data of an app, for maintainers.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct BackupSummary {
    pub id: String,
    pub kind: BackupKind,
    /// The commit whose program had the data.
    pub commit: Option<String>,
    pub created_at: DateTime<Utc>,
    /// Whether it is in the store and was read back. Before that, it is only a copy beside the data.
    pub is_stored: bool,
    pub stored_bytes: i64,
    /// Why it could not be stored so far.
    pub error: Option<String>,
    /// When the app last started on it, as a test.
    pub tested_at: Option<DateTime<Utc>>,
    /// Why it didn't start.
    pub test_error: Option<String>,
    /// When it goes, as someone deleted the data.
    pub expires_at: Option<DateTime<Utc>>,
}

/// The data of a project's production app, for maintainers.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct AppDataSummary {
    /// `None` if there is none.
    pub size_mib: Option<i64>,
    /// How much of the disk its files take, and how much they can. `None` if the app didn't run since the server
    /// started.
    pub used_bytes: Option<u64>,
    pub capacity_bytes: Option<u64>,
    /// Whether the version that is online stores data.
    pub is_used: bool,
    /// When a version got it last.
    pub ran_at: Option<DateTime<Utc>>,
    /// Someone is changing it.
    pub is_changing: bool,
    /// Since when an app that stops has been storing it, if that takes very long.
    pub stores_since: Option<DateTime<Utc>>,
    /// Whether the backups are elsewhere than on this server.
    pub is_elsewhere: bool,
    /// Whether the viewer may change its size.
    pub can_resize: bool,
    /// The newest first.
    pub backups: Vec<BackupSummary>,
}

pub(crate) async fn data_of(
    state: &AppState,
    user: &user::Model,
    path: &str,
) -> ApiResult<AppDataSummary> {
    let project = sites::maintained(state, user, path).await?;
    let (id, storage) = (project.id.storage_id(), state.registry.storage());
    let data = project_app_data::Entity::find_by_id(project.id.clone());
    let data = data.one(&state.db).await?;
    let version = sites::production_app(&state.db, &project.id, None).await?;
    let version = version.filter(|version| version.app.data);
    let usage = match &state.apps {
        Some(apps) => {
            apps.usage_now(id, version.as_ref().map(|version| version.id))
                .await
        }
        None => None,
    };
    let usage = usage.filter(|_| data.is_some());
    let disks = state.apps.as_ref().and_then(Apps::disks);
    let backups = project_app_backup::Entity::find()
        .filter(project_app_backup::Column::ProjectId.eq(project.id))
        .order_by_desc(project_app_backup::Column::CreatedAt);
    let backups = backups.all(&state.db).await?.into_iter();
    Ok(AppDataSummary {
        size_mib: data.as_ref().map(|data| data.size_mib),
        used_bytes: usage.map(|usage| usage.used),
        capacity_bytes: usage.map(|usage| usage.size),
        is_used: version.is_some(),
        ran_at: data.and_then(|data| data.ran_at),
        is_changing: disks.is_some_and(|disks| disks.try_change(id).is_none()),
        stores_since: (state.apps.iter())
            .flat_map(|apps| apps.stuck(id, false))
            .map(|stuck| stuck.since)
            .min(),
        is_elsewhere: storage.assets_dir().is_none(),
        can_resize: user.is_admin,
        backups: backups
            .map(|row| BackupSummary {
                id: row.id.to_string(),
                kind: row.kind,
                commit: row.commit_id,
                created_at: row.created_at,
                is_stored: row.verified_at.is_some(),
                stored_bytes: row.stored_bytes,
                error: row.error.map(|_| NOT_STORED.to_owned()),
                tested_at: row.tested_at,
                test_error: row.test_error,
                expires_at: row.expires_at,
            })
            .collect(),
    })
}

/// What to restore.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Restore {
    pub backup: String,
    #[serde(default)]
    pub untried: bool,
}

async fn backup_of(
    state: &AppState,
    project: &ProjectId,
    id: &str,
) -> ApiResult<project_app_backup::Model> {
    let missing = || ApiError::not_found("backup_not_found", "The project has no such backup.");
    let id = ProjectAppBackupId::parse(id).map_err(|_| missing())?;
    let backup = project_app_backup::Entity::find_by_id(id)
        .filter(project_app_backup::Column::ProjectId.eq(project.clone()));
    backup.one(&state.db).await?.ok_or_else(missing)
}

/// The apps of this server and their disks, which are there.
async fn with_disks(state: &AppState) -> ApiResult<(&Apps, &Disks)> {
    let found = state
        .apps
        .as_ref()
        .and_then(|apps| Some((apps, apps.disks()?)));
    let (apps, disks) = found.ok_or_else(|| refused("no_app_data", app_data::REFUSAL))?;
    if !disks.is_mounted().await.map_err(ApiError::internal)? {
        return Err(refused("no_app_data", app_data::AWAY));
    }
    Ok((apps, disks))
}

async fn data_row(state: &AppState, project: &ProjectId) -> ApiResult<project_app_data::Model> {
    let data = project_app_data::Entity::find_by_id(project.clone());
    data.one(&state.db).await?.ok_or_else(|| {
        ApiError::not_found(
            "data_not_found",
            "The app of this project has stored no data.",
        )
    })
}

/// Makes a backup of the data of the project at `path` now.
pub(crate) async fn back_up(
    state: &AppState,
    user: &user::Model,
    path: &str,
) -> ApiResult<AppDataSummary> {
    let project = sites::maintained(state, user, path).await?;
    let (apps, disks) = with_disks(state).await?;
    let data = data_row(state, &project.id).await?;
    let (id, by) = (project.id.clone(), user.id.clone());
    // One that waits already would fill the disk together with this one.
    let stored = disks.backups.store_before(&id).await;
    stored.map_err(|why| refused("no_backup", why))?;
    let (state_, apps) = (state.clone(), apps.clone());
    let made = uninterrupted(async move {
        let made = apps.back_up_now(data).await.map_err(|error| {
            tracing::error!(project = %id, "no backup of the data of an app: {error:#}");
            refused("no_backup", NOT_NOW)
        })?;
        made.map_err(|why| refused("no_backup", why))?;
        let newest = project_app_backup::Entity::find()
            .filter(project_app_backup::Column::ProjectId.eq(id.clone()))
            .order_by_desc(project_app_backup::Column::CreatedAt);
        let newest = newest.one(&state_.db).await?;
        let (change, newest) = (DataChange::BackedUp, newest.as_ref());
        Ok(secrets::record_data(&state_.db, &id, change, newest, &by).await?)
    });
    made.await?;
    data_of(state, user, path).await
}

/// Whose data to delete.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Delete {
    /// The path of the project, so that nobody does it by accident.
    pub project: String,
}

/// Deletes the data of the project at `path`, after a last backup. That and the others go after [`BACKUPS_KEPT`].
pub(crate) async fn delete(
    state: &AppState,
    user: &user::Model,
    path: &str,
    what: &Delete,
) -> ApiResult<AppDataSummary> {
    let project = sites::maintained(state, user, path).await?;
    if what.project != project.path {
        let why = "Give the path of the project to delete the data of its app.";
        return Err(ApiError::bad_request("wrong_project", why));
    }
    let (state_, by) = (state.clone(), user.id.clone());
    let working = state.background.working();
    let deleted = uninterrupted(async move {
        let _working = working;
        delete_data(&state_, &project.id, &by).await
    });
    deleted.await?;
    tracing::info!(project = path, user = %user.id, "deleted the data of an app");
    data_of(state, user, path).await
}

async fn delete_data(state: &AppState, project: &ProjectId, by: &UserId) -> ApiResult<()> {
    let (apps, disks) = with_disks(state).await?;
    let id = project.storage_id();
    let _changing = (disks.try_change(id)).ok_or_else(|| refused("ci_busy", BUSY))?;
    data_row(state, project).await?;
    let _said = Said(disks, id);
    disks.say(id, Some(DELETES));
    apps.retire_production(id);
    let leased = tokio::time::timeout(DISK_WAIT, disks.lease_production(id)).await;
    let _lease = leased.map_err(|_| refused("ci_busy", STILL_STORES))?;
    // A visitor may have started another version meanwhile.
    let data = data_row(state, project).await?;
    let disk = disks.dir_of(project).join(&data.disk);
    if disk.try_exists()? {
        back_up_last(disks, &data, BackupKind::Deleted).await?;
    }
    disks.step("backed up").await;
    let txn = write_txn(&state.db).await?;
    still_maintains(&txn, project, by).await?;
    // Those of an earlier deletion keep their date.
    let expires = project_app_backup::Entity::update_many()
        .col_expr(
            project_app_backup::Column::ExpiresAt,
            Expr::value(Utc::now() + BACKUPS_KEPT),
        )
        .filter(project_app_backup::Column::ProjectId.eq(project.clone()))
        .filter(project_app_backup::Column::ExpiresAt.is_null());
    expires.exec(&txn).await?;
    project_app_data::Entity::delete_by_id(project.clone())
        .exec(&txn)
        .await?;
    secrets::record_data(&txn, project, DataChange::Deleted, None, by).await?;
    txn.commit().await?;
    disks.step("deleted").await;
    disks.usage.lock().remove(&id);
    if let Err(error) = blocking(move || remove(&disk)).await {
        tracing::warn!("could not delete a disk: {error:#}");
    }
    disks.step("removed").await;
    Ok(())
}

/// Backs up `data`, whose disk goes. The caller has the lease.
async fn back_up_last(
    disks: &Disks,
    data: &project_app_data::Model,
    kind: BackupKind,
) -> ApiResult<()> {
    let stored = disks.backups.store_before(&data.project_id).await;
    stored.map_err(|why| refused("no_backup", why))?;
    let saved = disks.backups.before_change(data, kind, None).await;
    let saved = saved.map_err(ApiError::internal)?;
    saved.map_err(|why| refused("no_backup", why))
}

/// The new size of a disk.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Resize {
    pub size_mib: u32,
}

/// Lets the data of the project at `path` take more. An app that runs starts again. Only for server admins.
pub(crate) async fn resize(
    state: &AppState,
    user: &user::Model,
    path: &str,
    to: &Resize,
) -> ApiResult<AppDataSummary> {
    let project = sites::maintained(state, user, path).await?;
    if !user.is_admin {
        return Err(ApiError::forbidden(
            "Only a server admin can change the size of the data.",
        ));
    }
    let (_, disks) = with_disks(state).await?;
    let txn = write_txn(&state.db).await?;
    let data = project_app_data::Entity::find_by_id(project.id.clone());
    let data = data.one(&txn).await?.ok_or_else(|| {
        ApiError::not_found(
            "data_not_found",
            "The app of this project has stored no data.",
        )
    })?;
    let size_mib = i64::from(to.size_mib);
    if size_mib < data.size_mib || to.size_mib > app_data::MAX_DISK_MIB {
        let (least, most) = (data.size_mib, app_data::MAX_DISK_MIB);
        let why = format!("The data can only get larger: from {least} to {most} MiB.");
        return Err(ApiError::bad_request("bad_size", why));
    }
    let more = size_mib - data.size_mib;
    if !disks.can_promise(&txn, &project.id, more).await? {
        let why =
            "This server has no room for that. It gives apps three quarters of --apps-data-mib.";
        return Err(refused("no_app_data", why));
    }
    let mut row = data.into_active_model();
    row.size_mib = Set(size_mib);
    row.update(&txn).await?;
    secrets::record_data(&txn, &project.id, DataChange::Resized, None, &user.id).await?;
    txn.commit().await?;
    data_of(state, user, path).await
}

/// The files in the backup `id` of the project at `path` as `.tar.zst`, with a name for them. The audit log has it
/// before the first byte. The last part goes once they are sent.
pub(crate) async fn files(
    state: &AppState,
    user: &user::Model,
    path: &str,
    id: &str,
) -> ApiResult<(String, std::fs::File, Sending)> {
    let project = sites::maintained(state, user, path).await?;
    let backup = backup_of(state, &project.id, id).await?;
    let (apps, disks) = with_disks(state).await?;
    let sending = disks.try_send(project.id.storage_id()).ok_or_else(|| {
        refused(
            "ci_busy",
            "The files are being downloaded already, or too many others are. Try again once that is done.",
        )
    })?;
    let one = disks.downloading.try_lock();
    let _one = one.map_err(|_| {
        refused(
            "ci_busy",
            "Another download is being prepared. Try again soon.",
        )
    })?;
    let disk = disks.backups.unpack(&backup).await;
    let disk = disk.map_err(|error| not_unpacked(&backup, &error))?;
    let packed = apps.archive(disks, project.id.storage_id(), &disk).await;
    let packed = packed.map_err(|error| {
        tracing::error!(id = %backup.id, "could not read the files of a backup: {error:#}");
        refused(
            "unreadable_backup",
            "The files of the backup can't be read. The log of the server says why.",
        )
    })?;
    let file = packed
        .ok_or_else(|| refused("no_place", "All places for apps are taken. Try again soon."))?;
    disks.step("packed").await;
    let change = DataChange::Downloaded;
    let txn = write_txn(&state.db).await?;
    still_maintains(&txn, &project.id, &user.id).await?;
    secrets::record_data(&txn, &project.id, change, Some(&backup), &user.id).await?;
    txn.commit().await?;
    let name = path.replace('/', "-");
    let at = backup.created_at.format("%Y-%m-%d-%H%M");
    Ok((format!("{name}-data-{at}.tar.zst"), file, sending))
}

/// Gives production of the project at `path` the data of a backup. What it has now becomes a backup, too.
pub(crate) async fn restore(
    state: &AppState,
    user: &user::Model,
    path: &str,
    what: &Restore,
) -> ApiResult<AppDataSummary> {
    let project = sites::maintained(state, user, path).await?;
    let backup = backup_of(state, &project.id, &what.backup).await?;
    let version = sites::production_app(&state.db, &project.id, None).await?;
    let change = Change {
        project,
        version: version.filter(|version| version.app.data),
        puts_online: None,
        backup: Some(backup),
        own_data: false,
        untried: what.untried,
        by: user.id.clone(),
    };
    start(state, change).await?;
    tracing::info!(project = path, user = %user.id, backup = what.backup, "restored the data of an app");
    data_of(state, user, path).await
}

/// When the backups were made that [`before`] finds, by the ID of the deployment.
pub(crate) async fn befores(
    db: &impl ConnectionTrait,
    project: &ProjectId,
) -> Result<BTreeMap<i64, DateTime<Utc>>, DbErr> {
    let data = project_app_data::Entity::find_by_id(project.clone());
    let Some(data) = data.one(db).await? else {
        return Ok(BTreeMap::new());
    };
    let made = project_app_backup::Entity::find()
        .filter(project_app_backup::Column::ProjectId.eq(project.clone()));
    let made = made.all(db).await?.into_iter();
    let made: BTreeMap<String, DateTime<Utc>> = made
        .map(|row| (row.id.to_string(), row.created_at))
        .collect();
    let befores: BTreeMap<String, String> =
        serde_json::from_str(data.befores.as_deref().unwrap_or("{}"))
            .map_err(|error| DbErr::Json(error.to_string()))?;
    let found = befores.into_iter().filter_map(|(deployment, id)| {
        let deployment = deployment.parse().ok()?;
        let is_own = data.last_deployment == Some(deployment) && data.has_started;
        Some((deployment, *made.get(&id).filter(|_| !is_own)?))
    });
    Ok(found.collect())
}

/// The backup of what `deployment` had when another version got the data after it. `None` if none did so far, so that it
/// is the data of today. Never an older one: if that backup is gone, this fails.
pub(crate) async fn before(
    state: &AppState,
    project: &ProjectId,
    deployment: i64,
) -> ApiResult<Option<project_app_backup::Model>> {
    let missing = || ApiError::not_found("backup_not_found", NO_BEFORE);
    let data = project_app_data::Entity::find_by_id(project.clone());
    let data = data.one(&state.db).await?.ok_or_else(missing)?;
    if data.last_deployment == Some(deployment) && data.has_started {
        return Ok(None);
    }
    let befores: BTreeMap<String, ProjectAppBackupId> =
        serde_json::from_str(data.befores.as_deref().unwrap_or("{}"))
            .map_err(ApiError::internal)?;
    let id = befores.get(&deployment.to_string()).ok_or_else(missing)?;
    let backup = project_app_backup::Entity::find_by_id(id.clone());
    backup.one(&state.db).await?.ok_or_else(missing).map(Some)
}

#[treat::rpc(browser)]
pub async fn app_data(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<AppDataSummary> {
    data_of(state, viewer.user(), &path).await
}

#[treat::rpc(browser)]
pub async fn back_up_app_data(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<AppDataSummary> {
    back_up(state, viewer.user(), &path).await
}

#[treat::rpc(browser)]
pub async fn restore_app_data(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    backup: String,
    untried: bool,
) -> ApiResult<AppDataSummary> {
    let restored = restore(state, viewer.user(), &path, &Restore { backup, untried }).await?;
    state.live.touch(&path).await;
    Ok(restored)
}

#[treat::rpc(browser)]
pub async fn delete_app_data(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    project: String,
) -> ApiResult<AppDataSummary> {
    delete(state, viewer.user(), &path, &Delete { project }).await
}

#[treat::rpc(browser)]
pub async fn resize_app_data(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    size_mib: u32,
) -> ApiResult<AppDataSummary> {
    resize(state, viewer.user(), &path, &Resize { size_mib }).await
}
