//! Backups of the stored data of apps ([`app_data`](crate::server::app_data)): copies of the disk of production,
//! encrypted, as assets of the project ([`APP_DATA`]). [`backup_format`] says how they are written.
//!
//! A backup is made in two steps. [`Backups::copy`] makes a copy of the disk beside it, which outlasts a power cut,
//! and its row. That is quick, so a new version starts right after it. [`Backups::store_waiting`] then puts it into
//! the store and reads it back. Only then it counts, its copy goes, and older ones may go ([`superfluous`]). So
//! a store that fails costs no backup. While a copy waits that can't be stored, no other version starts with the
//! data.
//!
//! Each has a key of its own, which `secrets.key` encrypts for its row. Without that, no backup can be read.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context as _, bail, ensure};
use chrono::{DateTime, Datelike as _, TimeDelta, Utc};
use futures::{StreamExt as _, TryStreamExt as _};
use parking_lot::Mutex;
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, ConnectionTrait as _, DatabaseConnection, DbErr,
    EntityTrait as _, IntoActiveModel as _, QueryFilter as _, QueryOrder as _, Set,
};
use tokio::sync::{Mutex as Lock, Notify};
use tokio_util::io::{StreamReader, SyncIoBridge};
use tokio_util::sync::CancellationToken;

use crate::server::app_data::{
    Free, MIN_FREE, copy_disk, copy_to, free_space, is_mounted, lock_disk, make_root,
    new_disk_name, new_file, place, remove, share,
};
use crate::server::backup_format::{self, KEY_BYTES};
use crate::server::ci_cache::blocking;
use crate::server::data_lock;
use crate::server::db::{self, write_txn};
use crate::server::entities::{project_app_backup, project_app_data};
use crate::server::enums::BackupKind;
use crate::server::project_data::ProjectFiles;
use crate::server::query::{scalar, statement};
use crate::server::restore;
use crate::server::secrets::SecretVault;
use crate::server::storage::{self, Blobs, Storage};
use crate::server::store_id;
use crate::server::typeid::{ProjectAppBackupId, ProjectId};

type Row = project_app_backup::Model;

/// Why a version doesn't start with the data of another one.
pub(super) const NOT_STORED: &str = "The last backup of the data can't be stored, so no other version of the app starts with it. The log of the \
     server says why.";
pub(super) const NO_SPACE: &str = "The disk of this server has no room for a backup of the data, which other versions of the app need to start.";

/// How often the data of an app that runs is copied.
const EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// Kept of those made by time: the newest ones, and the newest one of each of the last days and weeks that have
/// any.
const NEWEST: usize = 4;
const DAYS: usize = 7;
const WEEKS: usize = 4;
/// Kept of the others, of each kind.
const OF_OTHERS: usize = 5;
/// How long one stays of what a restore replaced.
const REPLACED: TimeDelta = TimeDelta::days(7);
/// All of a project take at most so many times the size of its disk.
const TIMES_DISK: u64 = 4;
/// How long the store may take for a backup, and a second more for each 4 MiB of the disk.
const STORE_LIMIT: Duration = Duration::from_secs(10 * 60);
/// How long another version waits for the last backup, if the disk is small.
const STORE_WAIT: Duration = Duration::from_secs(90);
/// But so many always stay.
const ALWAYS: usize = 2;

/// Makes and keeps the backups of this server.
pub struct Backups {
    db: DatabaseConnection,
    data_dir: PathBuf,
    storage: Arc<Storage>,
    vault: Arc<SecretVault>,
    pub(super) free: Free,
    /// Those of a project are stored one after the other.
    storing: Mutex<HashMap<ProjectId, Arc<Lock<()>>>>,
    /// A copy waits to be stored.
    pub(super) waiting: Notify,
}

/// What an encrypted key is for: its row, and no other one.
pub(crate) fn bound_to(project: &ProjectId, id: &ProjectAppBackupId) -> String {
    format!("{project}/backup/{id}")
}

/// The copy of the disk that waits to be stored, in the directory of the project.
pub(super) fn copy_name(id: &ProjectAppBackupId) -> String {
    format!("backup-{id}.img")
}

/// When the file `path` changed last, in microseconds since the epoch.
fn changed_at(path: &Path) -> anyhow::Result<i64> {
    let modified = path.metadata()?.modified()?;
    let since = modified.duration_since(UNIX_EPOCH).unwrap_or_default();
    Ok(i64::try_from(since.as_micros())?)
}

impl Backups {
    pub fn new(
        db: DatabaseConnection,
        data_dir: PathBuf,
        storage: Arc<Storage>,
        vault: Arc<SecretVault>,
    ) -> Self {
        Self {
            db,
            data_dir,
            storage,
            vault,
            free: Arc::new(free_space),
            storing: Mutex::default(),
            waiting: Notify::new(),
        }
    }

    fn dir(&self, project: &ProjectId) -> PathBuf {
        ProjectFiles::AppData.dir(&self.data_dir, project)
    }

    /// The projects whose data has changed since their last backup, if that is old enough. While a copy waits to
    /// be stored, its project makes none by time, so that they don't fill the disk.
    pub async fn due(&self) -> anyhow::Result<Vec<project_app_data::Model>> {
        let mut due = Vec::new();
        for data in project_app_data::Entity::find().all(&self.db).await? {
            let last = self.newest(&data.project_id).await?;
            let path = self.dir(&data.project_id).join(&data.disk);
            if let Some(last) = last {
                let age = (Utc::now() - last.created_at).to_std().unwrap_or_default();
                if age < EVERY || last.verified_at.is_none() {
                    continue;
                }
                match blocking(move || changed_at(&path)).await {
                    Ok(changed) if changed == last.changed_at => continue,
                    Ok(_) => {}
                    // The app says that its data is missing.
                    Err(_) => continue,
                }
            } else if data.last_deployment.is_none() || !path.exists() {
                continue;
            }
            due.push(data);
        }
        Ok(due)
    }

    async fn newest(&self, project: &ProjectId) -> anyhow::Result<Option<Row>> {
        let rows = project_app_backup::Entity::find()
            .filter(project_app_backup::Column::ProjectId.eq(project.clone()))
            .order_by_desc(project_app_backup::Column::CreatedAt);
        Ok(rows.one(&self.db).await?)
    }

    /// Whether another copy of the disk `path` fits, and with `stored` also a backup in the store, if that is on the
    /// same file system.
    pub(super) async fn has_space(&self, path: &Path, stored: bool) -> anyhow::Result<bool> {
        let (path, free) = (path.to_owned(), self.free.clone());
        let assets = self.storage.assets_dir().filter(|_| stored);
        let assets = assets.map(Path::to_owned);
        blocking(move || {
            use std::os::unix::fs::MetadataExt as _;

            let dir = path.parent().context("a disk has no directory")?;
            let used = path.metadata()?.blocks() * 512;
            let device = |path: &Path| path.metadata().map(|meta| meta.dev());
            let is_beside = match assets {
                Some(assets) => device(&assets)? == device(dir)?,
                None => false,
            };
            let mut needed = if copies_take_no_space(dir)? { 0 } else { used };
            if is_beside {
                // What doesn't get smaller takes a little more there.
                needed += used + used / 64;
            }
            Ok(needed == 0 || free(dir)? >= needed + MIN_FREE)
        })
        .await
    }

    /// Makes a copy of the disk of `data` that waits to be stored. `copy` gets the path of a file to make, and gives it
    /// back, while nobody else can change the disk, or as of one instant. If this is what a deployment loses, the row says so, and
    /// with `next` that this one has the data from now on. The inner error says to people why there is none.
    pub async fn copy(
        &self,
        data: &project_app_data::Model,
        kind: BackupKind,
        next: Option<i64>,
        copy: impl AsyncFnOnce(tempfile::TempPath) -> anyhow::Result<tempfile::TempPath>,
    ) -> anyhow::Result<Result<(), String>> {
        let dir = self.dir(&data.project_id);
        let disk = dir.join(&data.disk);
        if !self.has_space(&disk, true).await? {
            return Ok(Err(NO_SPACE.to_owned()));
        }
        let id = ProjectAppBackupId::new();
        // The file grows only with the next start, so the row may say more. If the file has more, a machine that was
        // taken over did that, and packing it fails.
        let of_disk = move || Ok((changed_at(&disk)?, disk.metadata()?.len() >> 20));
        let (changed_at, disk_mib) = blocking(of_disk).await?;
        // Deletes it if this fails or is dropped.
        let copied = tempfile::TempPath::try_from_path(dir.join(format!("tmp-{id}.img")))?;
        let copied = copy(copied).await?;
        let (_, key) = self.new_key(&data.project_id, &id)?;
        let to = dir.join(copy_name(&id));
        blocking(move || place(copied, &to)).await?;
        let row = project_app_backup::ActiveModel {
            id: Set(id.clone()),
            project_id: Set(data.project_id.clone()),
            kind: Set(kind),
            disk: Set(data.disk.clone()),
            commit_id: Set(data.last_commit.clone()),
            disk_mib: Set(data.size_mib.min(i64::try_from(disk_mib)?)),
            changed_at: Set(changed_at),
            created_at: Set(Utc::now()),
            key: Set(key),
            stored_bytes: Set(0),
            ..Default::default()
        };
        // If this fails, the copy is a file that no row names.
        let txn = write_txn(&self.db).await?;
        let inserted = project_app_backup::Entity::insert(row).exec_without_returning(&txn);
        inserted.await?;
        let is_lost = matches!(kind, BackupKind::Change | BackupKind::Replaced);
        if let Some(had) = data.last_deployment.filter(|_| is_lost) {
            // One whose program never started with it keeps the note from when it lost its own.
            let noted =
                "UPDATE project_app_data SET befores = json_set(coalesce(befores, '{}'), ?, ?)
                         WHERE project_id = ? AND has_started";
            let project = data.project_id.as_str();
            let of = [
                format!("$.\"{had}\"").into(),
                id.as_str().into(),
                project.into(),
            ];
            txn.execute_raw(statement(noted, of)).await?;
        }
        if let Some(next) = next {
            let has = "UPDATE project_app_data SET last_deployment = ?1, has_started = FALSE,
                           last_commit = (SELECT commit_id FROM site_deployments WHERE id = ?1)
                       WHERE project_id = ?2";
            let of = [next.into(), data.project_id.as_str().into()];
            txn.execute_raw(statement(has, of)).await?;
        }
        txn.commit().await?;
        self.waiting.notify_one();
        Ok(Ok(()))
    }

    /// Makes a copy of the disk of `project`, whose lease the caller has.
    pub(crate) async fn copy_asleep(
        &self,
        project: &ProjectId,
        kind: BackupKind,
    ) -> anyhow::Result<Result<(), String>> {
        // Another version may have had it since the caller looked.
        let data = project_app_data::Entity::find_by_id(project.clone());
        let Some(data) = data.one(&self.db).await? else {
            return Ok(Ok(()));
        };
        self.copy_unused(&data, kind, None).await
    }

    /// Makes a copy of the disk of `data`, which nobody uses.
    async fn copy_unused(
        &self,
        data: &project_app_data::Model,
        kind: BackupKind,
        next: Option<i64>,
    ) -> anyhow::Result<Result<(), String>> {
        let disk = self.dir(&data.project_id).join(&data.disk);
        let copy = async |to| copy_to(lock_disk(&disk).await?, to).await;
        self.copy(data, kind, next, copy).await
    }

    /// Makes a copy of the disk `data`, which nobody uses, before the deployment `next` gets it, or something
    /// replaces it. The last one has to be
    /// stored ([`Self::store_before`]). The inner error says to people why that must not start yet.
    pub(super) async fn before_change(
        &self,
        data: &project_app_data::Model,
        kind: BackupKind,
        next: Option<i64>,
    ) -> anyhow::Result<Result<(), String>> {
        if !self.that_wait(Some(&data.project_id)).await?.is_empty() {
            return Ok(Err(NOT_STORED.to_owned()));
        }
        self.copy_unused(data, kind, next).await
    }

    /// Stores the backup of `project` that waits, before another version gets its data. The error is for people.
    pub(super) async fn store_before(&self, project: &ProjectId) -> Result<(), String> {
        let disk = "SELECT size_mib FROM project_app_data WHERE project_id = ?";
        let disk = scalar(&self.db, disk, [project.as_str().into()]).await;
        let disk: i64 = disk.ok().flatten().unwrap_or_default();
        // 20 MiB a second.
        let wait = STORE_WAIT + Duration::from_secs(u64::try_from(disk).unwrap_or_default() / 20);
        let stored = tokio::time::timeout(wait, self.store_waiting(project)).await;
        let stored = stored
            .unwrap_or_else(|_| Err(anyhow::anyhow!("storing the last backup takes too long")));
        stored.map_err(|error| {
            tracing::error!(%project, "no other version starts with the data: {error:#}");
            NOT_STORED.to_owned()
        })
    }

    /// The backups whose copies wait to be stored, or those of `project`, the oldest first.
    async fn that_wait(&self, project: Option<&ProjectId>) -> Result<Vec<Row>, DbErr> {
        let mut waiting = project_app_backup::Entity::find()
            .filter(project_app_backup::Column::VerifiedAt.is_null())
            .order_by_asc(project_app_backup::Column::CreatedAt);
        if let Some(project) = project {
            waiting = waiting.filter(project_app_backup::Column::ProjectId.eq(project.clone()));
        }
        waiting.all(&self.db).await
    }

    /// Stores the copies of all projects that wait. It logs what fails.
    pub async fn store_all(&self) -> anyhow::Result<()> {
        let mut done = HashSet::new();
        for row in self.that_wait(None).await? {
            if done.insert(row.project_id.clone()) {
                let _ = self.store_waiting(&row.project_id).await;
            }
        }
        Ok(())
    }

    /// Stores the copies of `project` that wait, the oldest first. Goes on after one that fails, and gives the first
    /// error. The others don't wait for it.
    pub async fn store_waiting(&self, project: &ProjectId) -> anyhow::Result<()> {
        if self.that_wait(Some(project)).await?.is_empty() {
            return Ok(());
        }
        let lock = {
            let mut storing = self.storing.lock();
            storing.retain(|_, lock| Arc::strong_count(lock) > 1);
            storing.entry(project.clone()).or_default().clone()
        };
        let _storing = lock.lock().await;
        let mut failed = Ok(());
        for row in self.that_wait(Some(project)).await? {
            let id = row.id.clone();
            let limit = STORE_LIMIT + Duration::from_secs(u64::try_from(row.disk_mib)? / 4);
            let stored = tokio::time::timeout(limit, self.store(row)).await;
            let stored = stored.unwrap_or_else(|_| Err(anyhow::anyhow!("the store took too long")));
            let Err(error) = stored else {
                continue;
            };
            tracing::error!(%project, %id, "could not store a backup of the data of an app: {error:#}");
            let note = project_app_backup::Entity::update_many()
                .col_expr(
                    project_app_backup::Column::Error,
                    format!("{error:#}").into(),
                )
                .filter(project_app_backup::Column::Id.eq(id));
            note.exec(&self.db).await?;
            failed = failed.and(Err(error));
        }
        failed
    }

    /// Stores the copy of `row` and reads it back. Then it counts, and older ones can go.
    async fn store(&self, row: Row) -> anyhow::Result<()> {
        let project = row.project_id.clone();
        let copy = self.dir(&project).join(copy_name(&row.id));
        let row = if row.asset_id.is_some() {
            // The server ended before it was read back.
            row
        } else if copy.try_exists()? {
            self.put(row, &copy).await?
        } else if !is_mounted(&self.db, &self.data_dir).await? {
            bail!("the directory with the data of apps is not there");
        } else {
            tracing::error!(%project, id = %row.id, "the copy of a backup is gone before it was stored");
            project_app_backup::Entity::delete_by_id(row.id)
                .exec(&self.db)
                .await?;
            return Ok(());
        };
        let stored = match self.read(&row, |_, _| Ok(())).await {
            Ok(stored) => stored,
            Err(error) => {
                self.drop_asset(&row).await?;
                return Err(error.context("read it back"));
            }
        };
        let mut done = row.into_active_model();
        done.stored_bytes = Set(i64::try_from(stored)?);
        done.verified_at = Set(Some(Utc::now()));
        done.error = Set(None);
        done.update(&self.db).await?;
        blocking(move || remove(&copy)).await?;
        self.thin(&project).await
    }

    /// A key for the backup `id`, and the same as its row has it.
    fn new_key(
        &self,
        project: &ProjectId,
        id: &ProjectAppBackupId,
    ) -> anyhow::Result<([u8; KEY_BYTES], Vec<u8>)> {
        let mut key = [0; KEY_BYTES];
        getrandom::fill(&mut key).context("make a key")?;
        let sealed = self.vault.encrypt(&bound_to(project, id), &key)?;
        Ok((key, sealed))
    }

    fn key(&self, row: &Row) -> anyhow::Result<[u8; KEY_BYTES]> {
        let key = self
            .vault
            .decrypt(&bound_to(&row.project_id, &row.id), &row.key)?;
        <[u8; KEY_BYTES]>::try_from(&key[..]).context("the key has another length")
    }

    /// Puts the bytes of `row`, whose copy is the file `copy`, into the store.
    async fn put(&self, row: Row, copy: &Path) -> anyhow::Result<Row> {
        // A new one for each try: a store that lost a bit of the last one may keep that for the same bytes.
        let ((key, sealed), size) = (self.new_key(&row.project_id, &row.id)?, size_of(&row)?);
        let (stored, out) = tokio::io::duplex(1 << 20);
        let copy = copy.to_owned();
        let packing = tokio::task::spawn_blocking(move || {
            // Without an end in good order, the reader sees a file that ends too soon.
            backup_format::pack(&copy, size, &key, SyncIoBridge::new(out))
        });
        let project = row.project_id.storage_id();
        let put = self.storage.put_backup(project, stored).await;
        // Its error is the reason if both failed, unless it only says that nobody read on.
        let packed = packing.await?;
        let asset = match (put, packed.as_ref()) {
            (Ok(asset), Ok(_)) => asset,
            (Err(error), _) => {
                return Err(anyhow::Error::from(error).context("put it into the store"));
            }
            (Ok(_), Err(_)) => return Err(packed.unwrap_err().context("read the copy")),
        };
        let mut tx = self.storage.reference_backup(project, &asset).await?;
        treat::assets::sqlx::query(
            "UPDATE project_app_backups SET key = ?, asset_id = ?, sha256 = ? WHERE id = ?",
        )
        .bind(sealed)
        .bind(&asset)
        .bind(&packed?[..])
        .bind(row.id.as_str())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let rows = project_app_backup::Entity::find_by_id(row.id);
        rows.one(&self.db).await?.context("its row is gone")
    }

    /// Gives the pieces of the backup `row` to `put` on a thread where it may block. Unless this succeeds, they are
    /// worthless. Gives how many bytes are stored.
    pub(crate) async fn read(
        &self,
        row: &Row,
        mut put: impl FnMut(u64, &[u8]) -> io::Result<()> + Send + 'static,
    ) -> anyhow::Result<u64> {
        let (key, size) = (self.key(row)?, size_of(row)?);
        let asset = row.asset_id.as_deref().context("it is not stored")?;
        let hash = row.sha256.clone().context("it has no hash")?;
        let project = row.project_id.storage_id();
        let read = self.storage.read_backup(project, asset).await?;
        let read = read.context("it is gone from the store").context(Broken)?;
        let length = read.length();
        // Ends the reading if this future is dropped.
        let dropped = CancellationToken::new();
        let _dropped = dropped.clone().drop_guard();
        // Whether the store or `put` failed, and not what the backup has.
        let failed = Arc::new(AtomicBool::new(false));
        let (by_store, by_put) = (failed.clone(), failed.clone());
        let pieces = storage::pieces(read).map_err(move |error| {
            by_store.store(true, Ordering::Relaxed);
            io::Error::other(error)
        });
        let stored = StreamReader::new(pieces.take_until(dropped.cancelled_owned()));
        blocking(move || {
            let stored = SyncIoBridge::new(Box::pin(stored));
            let put = move |offset, piece: &[u8]| {
                put(offset, piece).inspect_err(|_| by_put.store(true, Ordering::Relaxed))
            };
            let unpacked = backup_format::unpack(stored, size, &key, &hash, put);
            unpacked.map_err(|error| match failed.load(Ordering::Relaxed) {
                true => error,
                false => error.context(Broken),
            })
        })
        .await?;
        Ok(length)
    }

    /// Drops the asset of `row`, so that the copy is stored anew.
    async fn drop_asset(&self, row: &Row) -> anyhow::Result<()> {
        let mut tx = self.storage.write_tx().await?;
        if let Some(asset) = &row.asset_id {
            let project = row.project_id.storage_id();
            self.storage.drop_backup(&mut tx, project, asset).await?;
        }
        treat::assets::sqlx::query("UPDATE project_app_backups SET asset_id = NULL WHERE id = ?")
            .bind(row.id.as_str())
            .execute(&mut *tx)
            .await?;
        Ok(tx.commit().await?)
    }

    /// Deletes those of data that someone deleted a while ago. After a restore, they wait for an admin
    /// ([`restore::is_held`]): someone may have taken the data back since the backup.
    pub async fn drop_expired(&self) -> anyhow::Result<()> {
        if restore::is_held(&self.db).await? {
            return Ok(());
        }
        let old = project_app_backup::Entity::find()
            .filter(project_app_backup::Column::ExpiresAt.lte(Utc::now()));
        for row in old.all(&self.db).await? {
            let copy = self.dir(&row.project_id).join(copy_name(&row.id));
            self.delete(&row).await?;
            blocking(move || remove(&copy)).await?;
        }
        Ok(())
    }

    async fn delete(&self, row: &Row) -> anyhow::Result<()> {
        let mut tx = self.storage.write_tx().await?;
        if let Some(asset) = &row.asset_id {
            let project = row.project_id.storage_id();
            self.storage.drop_backup(&mut tx, project, asset).await?;
        }
        treat::assets::sqlx::query("DELETE FROM project_app_backups WHERE id = ?")
            .bind(row.id.as_str())
            .execute(&mut *tx)
            .await?;
        Ok(tx.commit().await?)
    }

    /// Whether the backups are elsewhere than on this server.
    pub fn is_elsewhere(&self) -> bool {
        self.storage.assets_dir().is_none()
    }

    /// Deletes the backups of `project` that newer ones replace.
    async fn thin(&self, project: &ProjectId) -> anyhow::Result<()> {
        let rows = project_app_backup::Entity::find()
            .filter(project_app_backup::Column::ProjectId.eq(project.clone()))
            .filter(project_app_backup::Column::VerifiedAt.is_not_null());
        let rows = rows.all(&self.db).await?;
        let disk = "SELECT size_mib FROM project_app_data WHERE project_id = ?";
        let disk: Option<i64> = scalar(&self.db, disk, [project.as_str().into()]).await?;
        let largest = rows.iter().map(|row| row.disk_mib).chain(disk).max();
        let room = (u64::try_from(largest.unwrap_or_default())? << 20) * TIMES_DISK;
        let made: Vec<Made> = rows.iter().map(Made::of).collect();
        let gone = superfluous(made, room);
        for row in rows.iter().filter(|row| gone.contains(&row.id)) {
            self.delete(row).await?;
        }
        Ok(())
    }

    /// The backups that have what the app of `data` had, or had before, the last one first: those of its disk, then the
    /// one that this was made from, and the earlier ones of the same data. Also how many others there are. Those are of
    /// data that someone replaced or deleted, and only a person may bring that back.
    async fn of_disk(&self, data: &project_app_data::Model) -> Result<(Vec<Row>, usize), DbErr> {
        let rows = project_app_backup::Entity::find()
            .filter(project_app_backup::Column::ProjectId.eq(data.project_id.clone()))
            .order_by_desc(project_app_backup::Column::CreatedAt);
        let rows = rows.all(&self.db).await?;
        let all = rows.len();
        let rows = rows.into_iter();
        let (mut own, others): (Vec<_>, Vec<_>) = rows.partition(|row| row.disk == data.disk);
        let from = |row: &Row| Some(&row.id) == data.made_from.as_ref();
        if let Some(from) = others.iter().position(from) {
            let disk = others[from].disk.clone();
            let earlier = others.into_iter().skip(from);
            own.extend(earlier.filter(|row| row.disk == disk));
        }
        let others = all - own.len();
        Ok((own, others))
    }

    /// Restores the last data that can be read of each app whose disk is missing. Only without a server.
    pub async fn restore_missing(&self) -> anyhow::Result<Vec<Restored>> {
        let root = ProjectFiles::AppData.root(&self.data_dir);
        let pool = self.db.get_sqlite_connection_pool();
        if !root.try_exists()? {
            // On a new machine.
            make_root(&self.db, &self.data_dir).await?;
        }
        ensure!(
            store_id::is_marked(pool, &root).await?,
            "{} is not the directory with the data of this database. If it has a file system of its own, mount that. \
             If that is gone for good, delete the directory",
            root.display()
        );
        let mut all = Vec::new();
        for data in project_app_data::Entity::find().all(&self.db).await? {
            let dir = self.dir(&data.project_id);
            if dir.join(&data.disk).try_exists()? {
                continue;
            }
            let path = "SELECT path FROM projects WHERE id = ?";
            let path = scalar(&self.db, path, [data.project_id.as_str().into()]).await?;
            let (rows, others) = self.of_disk(&data).await?;
            let mut restored = Restored {
                project: path.unwrap_or_else(|| data.project_id.to_string()),
                from: None,
                unreadable: Vec::new(),
                others,
            };
            for row in rows {
                match self.restore(&data, &row).await {
                    Ok(()) => {
                        restored.from = Some(row.created_at);
                        break;
                    }
                    Err(error) => restored.unreadable.push((row.created_at, error)),
                }
            }
            all.push(restored);
        }
        Ok(all)
    }

    /// Makes a file with the disk in `row` that is not finished, and goes with the result.
    pub(crate) async fn unpack(&self, row: &Row) -> anyhow::Result<tempfile::TempPath> {
        use std::os::unix::fs::FileExt as _;

        let dir = self.dir(&row.project_id);
        let copy = dir.join(copy_name(&row.id));
        let size = size_of(row)?;
        let (file, mut path) = {
            let dir = dir.clone();
            blocking(move || {
                let file = new_file(&dir)?;
                file.as_file().set_len(size)?;
                Ok(file.into_parts())
            })
            .await?
        };
        if row.verified_at.is_none() && copy.try_exists()? {
            path = blocking(move || {
                std::fs::remove_file(&path)?;
                copy_disk(&File::open(copy)?, &path)?;
                Ok(path)
            })
            .await?;
        } else {
            let (free, mut looked) = (self.free.clone(), 0);
            let put = move |offset, piece: &[u8]| {
                // Others would have to stop before the disk of the server is full.
                if looked % 64 == 0 && free(&dir)? < MIN_FREE {
                    return Err(io::ErrorKind::StorageFull.into());
                }
                looked += 1;
                file.write_all_at(piece, offset)
            };
            self.read(row, put).await?;
        }
        let to = path.to_path_buf();
        blocking(move || Ok(File::open(to)?.sync_all()?)).await?;
        Ok(path)
    }

    /// Makes a new disk from `row`, and gives it to the app of `data`. Whatever fails, `data` has the old one.
    async fn restore(&self, data: &project_app_data::Model, row: &Row) -> anyhow::Result<()> {
        let path = self.unpack(row).await?;
        let name = new_disk_name();
        let to = self.dir(&data.project_id).join(&name);
        blocking(move || place(path, &to)).await?;
        let mut data = data.clone().into_active_model();
        data.disk = Set(name);
        data.made_from = Set(Some(row.id.clone()));
        // As if the version that had it last had stored that itself.
        data.update(&self.db).await?;
        Ok(())
    }
}

/// The error that a backup itself is damaged or gone, and not only that it can't be read at the moment.
#[derive(Debug)]
pub(crate) struct Broken;

impl std::fmt::Display for Broken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the backup is damaged")
    }
}

/// What became of an app whose disk was missing.
pub struct Restored {
    /// The path of its project.
    pub project: String,
    /// When the backup was made. `None` if there is none that can be read.
    pub from: Option<DateTime<Utc>>,
    /// The newer ones, with the reasons.
    pub unreadable: Vec<(DateTime<Utc>, anyhow::Error)>,
    /// How many backups there are of data that someone replaced or deleted.
    pub others: usize,
}

/// What became of the data of an app, for the operator.
pub(crate) fn describe(restored: &Restored) -> Vec<String> {
    let project = &restored.project;
    let time = |at: DateTime<Utc>| at.format("%Y-%m-%d %H:%M UTC");
    let unreadable = restored.unreadable.iter();
    let mut lines: Vec<String> = unreadable
        .map(|(at, error)| {
            format!(
                "{project}: the backup of {} can't be read: {error:#}",
                time(*at)
            )
        })
        .collect();
    lines.push(match restored.from {
        Some(at) => format!("{project}: restored the data of its app of {}", time(at)),
        None => format!("{project}: there is no backup of the data of its app that can be read"),
    });
    if restored.from.is_none() && restored.others > 0 {
        lines.push(format!(
            "{project}: there are backups of data that someone replaced or deleted: {}. Whoever maintains it can restore one \
             in its settings",
            restored.others
        ));
    }
    lines
}

fn size_of(row: &Row) -> anyhow::Result<u64> {
    Ok(u64::try_from(row.disk_mib)? << 20)
}

/// Whether the file system of `dir` lets files share their bytes.
fn copies_take_no_space(dir: &Path) -> anyhow::Result<bool> {
    let from = tempfile::tempfile_in(dir)?;
    from.set_len(4096)?;
    Ok(share(&from, &tempfile::tempfile_in(dir)?))
}

/// A backup that is stored, for [`superfluous`].
#[derive(Clone, Debug)]
struct Made {
    id: ProjectAppBackupId,
    kind: BackupKind,
    at: DateTime<Utc>,
    bytes: u64,
    tested_at: Option<DateTime<Utc>>,
}

impl Made {
    fn of(row: &Row) -> Self {
        Self {
            id: row.id.clone(),
            kind: row.kind,
            at: row.created_at,
            bytes: u64::try_from(row.stored_bytes).unwrap_or_default(),
            tested_at: row.tested_at,
        }
    }
}

/// Those that newer ones replace. That doesn't depend on the time now, so an app that sleeps keeps all of them.
/// Together, those that stay take at most `room` bytes, but the newest [`ALWAYS`] stay in any case.
fn superfluous(mut made: Vec<Made>, room: u64) -> HashSet<ProjectAppBackupId> {
    made.sort_by_key(|made| std::cmp::Reverse((made.at, made.id.clone())));
    let mut kept: HashSet<ProjectAppBackupId> = HashSet::new();
    let by_time = || made.iter().filter(|made| made.kind == BackupKind::Time);
    kept.extend(by_time().take(NEWEST).map(|made| made.id.clone()));
    let day = |made: &Made| i64::from(made.at.num_days_from_ce());
    let week = |made: &Made| day(made).div_euclid(7);
    for (most, period) in [(DAYS, &day as &dyn Fn(&Made) -> i64), (WEEKS, &week)] {
        let mut seen = HashSet::new();
        for made in by_time() {
            if seen.len() == most {
                break;
            }
            if seen.insert(period(made)) {
                kept.insert(made.id.clone());
            }
        }
    }
    // It says when the next test is due, and is known to work.
    let tested = made.iter().filter(|made| made.tested_at.is_some());
    let mut stays: HashSet<ProjectAppBackupId> = HashSet::new();
    stays.extend(
        tested
            .max_by_key(|made| made.tested_at)
            .map(|made| made.id.clone()),
    );
    // Nothing else has what was replaced. For some days, the newest stay, and the first of each day: that is from before
    // someone tried one backup after the other. They take no room of the others, or that search would delete them.
    let newest = made.first().map(|made| made.at);
    let is_recent = |made: &&Made| newest.is_some_and(|newest| newest - made.at < REPLACED);
    let is_replaced =
        |made: &&Made| matches!(made.kind, BackupKind::Replaced | BackupKind::Deleted);
    let replaced = made.iter().filter(is_replaced);
    let recent: Vec<&Made> = replaced.filter(is_recent).collect();
    let firsts: HashMap<i64, &Made> = recent.iter().map(|made| (day(made), *made)).collect();
    let newest_ones = recent.iter().take(OF_OTHERS).copied();
    let apart: HashSet<ProjectAppBackupId> = (firsts.into_values().chain(newest_ones))
        .map(|made| made.id.clone())
        .collect();
    for kinds in [
        &[BackupKind::Change][..],
        &[BackupKind::Manual],
        &[BackupKind::Replaced, BackupKind::Deleted],
    ] {
        let of_kind = made.iter().filter(|made| kinds.contains(&made.kind));
        kept.extend(of_kind.take(OF_OTHERS).map(|made| made.id.clone()));
    }
    let mut taken = 0;
    let mut gone = HashSet::new();
    for (index, made) in made.into_iter().enumerate() {
        if apart.contains(&made.id) {
            continue;
        }
        let is_kept = index < ALWAYS
            || stays.contains(&made.id)
            || (kept.contains(&made.id) && taken + made.bytes <= room);
        if is_kept {
            taken += made.bytes;
        } else {
            // Older ones go before newer ones.
            if kept.contains(&made.id) {
                taken = room;
            }
            gone.insert(made.id);
        }
    }
    gone
}

/// Works on the data of apps while no server runs.
#[derive(clap::Args, Debug)]
pub struct AppDataArgs {
    #[command(subcommand)]
    command: AppDataCommand,
}

#[derive(clap::Subcommand, Debug)]
enum AppDataCommand {
    /// Restores the data of apps from backups. The server must not run.
    Restore {
        /// That of each app whose data is not on this server, from its newest backup that can be read. For
        /// example on a new machine.
        #[arg(long, required = true)]
        missing: bool,
    },
}

pub async fn run(
    storage: Arc<Storage>,
    database: &Path,
    blobs: Blobs,
    args: AppDataArgs,
) -> anyhow::Result<()> {
    let data_dir = &storage.local_dir().to_owned();
    let AppDataCommand::Restore { .. } = args.command;
    // Else the server could start an app with a disk that comes back right now.
    let _lock = data_lock::take(data_dir)?;
    // Or the server would not start beside the disks.
    storage.bind(database, &blobs).await?;
    let db = db::for_command(&storage).await?;
    let vault = Arc::new(SecretVault::open(data_dir, &db).await?);
    let backups = Backups::new(db, data_dir.to_owned(), storage, vault);
    let all = backups.restore_missing().await?;
    if all.is_empty() {
        println!("No data is missing.");
    }
    let mut lost = 0;
    for restored in all {
        lost += usize::from(restored.from.is_none());
        for line in describe(&restored) {
            println!("{line}");
        }
    }
    if lost > 0 {
        bail!("the data of {lost} apps is still missing");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn made(kind: BackupKind, hours: i64, bytes: u64) -> Made {
        let start = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        Made {
            id: ProjectAppBackupId::new(),
            kind,
            at: start + TimeDelta::hours(hours),
            bytes,
            tested_at: None,
        }
    }

    #[test]
    fn a_year_of_backups_leaves_recent_days_and_weeks() {
        let mut all: Vec<Made> = Vec::new();
        for step in 0..4 * 365 {
            all.push(made(BackupKind::Time, step * 6, 1));
            if step % 40 == 0 {
                all.push(made(BackupKind::Change, step * 6 + 1, 1));
            }
            let gone = superfluous(all.clone(), u64::MAX);
            assert!(!gone.contains(&all[all.len() - 1].id));
            all.retain(|made| !gone.contains(&made.id));
            assert!(
                all.len() <= NEWEST + DAYS + WEEKS + OF_OTHERS,
                "{}",
                all.len()
            );
        }
        let last = all.iter().map(|made| made.at).max().unwrap();
        let ages = |kind| {
            let of_kind = all.iter().filter(move |made| made.kind == kind);
            let mut ages: Vec<i64> = of_kind.map(|made| (last - made.at).num_hours()).collect();
            ages.sort_unstable();
            ages
        };
        let by_time = ages(BackupKind::Time);
        assert_eq!(by_time[..4], [0, 6, 12, 18]);
        for day in 1..=5 {
            let has_one = by_time
                .iter()
                .any(|age| (day * 24 - 24..day * 24 + 24).contains(age));
            assert!(has_one, "{day}: {by_time:?}");
        }
        assert!(by_time.last().unwrap() >= &(20 * 24), "{by_time:?}");
        assert_eq!(ages(BackupKind::Change).len(), OF_OTHERS);
        // The time alone changes nothing: whoever looks a year later finds the same.
        assert!(superfluous(all, u64::MAX).is_empty());
    }

    #[test]
    fn without_room_the_oldest_go_but_never_the_newest_two() {
        let all: Vec<Made> = (0..5).map(|n| made(BackupKind::Change, n, 10)).collect();
        let left = |room| {
            let gone = superfluous(all.clone(), room);
            let left = all.iter().filter(|made| !gone.contains(&made.id));
            left.map(|made| all.iter().position(|other| other.id == made.id).unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(left(50), [0, 1, 2, 3, 4]);
        assert_eq!(left(49), [1, 2, 3, 4]);
        assert_eq!(left(30), [2, 3, 4]);
        assert_eq!(left(1), [3, 4]);
        // A smaller older one doesn't stay in place of a newer one.
        let mut uneven = all.clone();
        uneven[2].bytes = 100;
        let gone = superfluous(uneven, 50);
        assert_eq!(gone.len(), 3);
    }
}
