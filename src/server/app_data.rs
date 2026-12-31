//! The stored data of apps: a disk of its own for each app with `data = true`, one sparse file on the local disk.
//! Only virtual machines look into it.
//!
//! * **Production** has one disk for each project. Its row in `project_app_data` names the file. No push deletes
//!   it: the row hangs on the project, not on its deployments. If the file is missing, the app doesn't start, as
//!   an empty one would look fine.
//! * **Each deployment of a preview** has one, which starts empty and goes with the deployment. It has no row, as
//!   its file can always be made again.
//!
//! One run of an app has a disk at a time: it holds the [`Lease`] until its machine is gone. A disk gets its name,
//! and then its row, only once it is formatted and on disk. So a crash leaves a disk without a row at worst. A
//! disk of production that no row names is kept for [`STRAY_KEPT`], as the database may be an older one that came
//! back from a backup.

use std::collections::{HashMap, HashSet};
use std::fs::{DirBuilder, File, FileTimes, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use chrono::Utc;
use parking_lot::Mutex;
use sea_orm::{
    ColumnTrait as _, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait as _,
    FromQueryResult, QueryFilter as _, Set,
};
use shelter_effects::app::{App, DataUsage, Disk};
use tokio::sync::{Mutex as Lock, OwnedMutexGuard};

use crate::AppState;
use crate::server::app_backups::{Backups, copy_name};
use crate::server::backup_format::each_piece;
use crate::server::ci_cache::blocking;
use crate::server::entities::{project_app_backup, project_app_data};
use crate::server::enums::BackupKind;
use crate::server::project_data::ProjectFiles;
use crate::server::query::{column, exists, scalar, statement};
use crate::server::secrets::SecretVault;
use crate::server::site_apps::Deployed;
use crate::server::storage::{ProjectId, Storage};
use crate::server::store_id;
use crate::server::typeid;

/// Why no app with data runs on a server without a budget for it.
pub const REFUSAL: &str = "This server stores no data of apps.";
pub(super) const NO_ROOM: &str = "This server has no room for the data of another app.";
const NO_PREVIEW_ROOM: &str = "This server has no room for the data of another preview.";
pub(super) const AWAY: &str = "The data of apps is not on this server at the moment. Its administrator finds more in the log.";
pub(super) const MISSING: &str = "The data of the app is missing on this server. Restore a backup.";
/// Why nothing else can have the disk, for people.
pub(super) const STILL_STORES: &str =
    "The app that ran before still stores its data on the disk of this server.";
pub(super) const HOST_FULL: &str = "The disk of this server is full.";

/// The largest that an admin can give an app.
pub(super) const MAX_DISK_MIB: u32 = 64 << 10;
/// The size of a new disk of production.
pub(super) const DISK_MIB: u32 = 1024;
/// That of each preview.
pub const PREVIEW_MIB: u32 = 256;

/// With less space than this left on the server's disk, no app with data runs. A write that fails there would
/// break its file system.
pub(super) const MIN_FREE: u64 = 1 << 30;

/// How long a disk of production stays that no row names.
const STRAY_KEPT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long a machine that is ending may have its disk.
const LOCK_LIMIT: Duration = Duration::from_secs(30);

const SWEEP: Duration = Duration::from_secs(60 * 60);

/// How many downloads are sent at once, each of another project.
const SENT_AT_ONCE: usize = 4;

/// Files that are not finished. A start of the server deletes them.
const UNFINISHED: &str = "tmp-";
const PREVIEW: &str = "preview-";
const DISK: &str = ".img";
/// Beside a disk that no row names, since then.
const STRAY: &str = ".unused";

/// Whose data it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Owner {
    Production(ProjectId),
    /// The ID of the deployment.
    Preview(i64),
    /// The right to change the data of production in several steps. Nobody waits for it.
    Change(ProjectId),
}

impl Owner {
    fn of(deployed: &Deployed) -> Self {
        match deployed.preview {
            true => Self::Preview(deployed.id),
            false => Self::Production(deployed.project),
        }
    }
}

/// The right to use a disk. Nobody else has it until this is dropped.
pub struct Lease {
    owner: Owner,
    _lock: OwnedMutexGuard<()>,
}

/// The free space where a directory is, in bytes.
pub(super) type Free = Arc<dyn Fn(&Path) -> std::io::Result<u64> + Send + Sync>;

/// The disks of the apps of this server.
pub struct Disks {
    db: DatabaseConnection,
    data_dir: PathBuf,
    budget_mib: u32,
    locks: Mutex<HashMap<Owner, Weak<Lock<()>>>>,
    /// Held while a disk is made, so that two don't take the same space.
    making: Lock<()>,
    free: Free,
    pub(crate) backups: Backups,
    /// What changes the data at the moment, for people.
    changing: Mutex<HashMap<ProjectId, &'static str>>,
    /// The apps of production whose data takes too long to copy while they run, and when that was tried last.
    pub(super) slow: Mutex<HashMap<ProjectId, tokio::time::Instant>>,
    /// How full the disks of production were when someone asked last.
    pub(super) usage: Mutex<HashMap<ProjectId, DataUsage>>,
    /// One backup is made a download at a time: it needs a virtual machine and space.
    pub(super) downloading: Lock<()>,
    /// The projects whose files are being sent.
    sending: Arc<Mutex<HashSet<ProjectId>>>,
    /// Sees each step of a change.
    #[cfg(test)]
    pub steps: Mutex<Option<Steps>>,
}

#[cfg(test)]
pub type Steps = Arc<dyn Fn(&'static str) -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

/// The right to send the files of a project, until it is dropped.
pub(crate) struct Sending(Arc<Mutex<HashSet<ProjectId>>>, ProjectId);

impl Drop for Sending {
    fn drop(&mut self) {
        self.0.lock().remove(&self.1);
    }
}

impl Disks {
    /// Production gets three quarters of `budget_mib`, by the sizes of its disks. Previews get the rest.
    pub fn new(
        db: DatabaseConnection,
        data_dir: PathBuf,
        storage: Arc<Storage>,
        vault: Arc<SecretVault>,
        budget_mib: u32,
    ) -> Self {
        let backups = Backups::new(db.clone(), data_dir.clone(), storage, vault);
        Self {
            db,
            data_dir,
            budget_mib,
            locks: Mutex::default(),
            making: Lock::default(),
            free: Arc::new(free_space),
            backups,
            changing: Mutex::default(),
            slow: Mutex::default(),
            usage: Mutex::default(),
            downloading: Lock::default(),
            sending: Arc::default(),
            #[cfg(test)]
            steps: Mutex::default(),
        }
    }

    #[cfg(test)]
    pub fn with_free(mut self, free: Free) -> Self {
        self.backups.free = free.clone();
        Self { free, ..self }
    }

    pub(super) async fn is_mounted(&self) -> anyhow::Result<bool> {
        is_mounted(&self.db, &self.data_dir).await
    }

    /// Warns if the file system can't hold the budget and two copies of the largest disk, which a try and a restore
    /// need.
    pub async fn warn_if_too_large(&self) {
        // Nothing else needs to know that at the start.
        if let Err(error) = self.look_if_too_large().await {
            tracing::warn!("could not look whether the data of apps fits on the disk: {error:#}");
        }
    }

    async fn look_if_too_large(&self) -> anyhow::Result<()> {
        let largest = "SELECT max(size_mib) FROM project_app_data";
        let largest: Option<Option<i64>> = scalar(&self.db, largest, []).await?;
        let largest = u64::try_from(largest.flatten().unwrap_or_default())?.max(DISK_MIB.into());
        let (root, data_dir) = (self.root(), self.data_dir.clone());
        let room = blocking(move || {
            let mut room = free_space(if root.try_exists()? { &root } else { &data_dir })?;
            // What the disks have already counts.
            for file in list(&root)? {
                room += file.path.metadata().map_or(0, |meta| meta.blocks() * 512);
            }
            Ok(room >> 20)
        });
        let (room, needed) = (room.await?, u64::from(self.budget_mib) + 2 * largest);
        if room < needed {
            tracing::warn!(
                "the data of apps may need {needed} MiB with --apps-data-mib={}, but the disk has only {room} MiB \
                 for it; lower the option or make room",
                self.budget_mib
            );
        }
        Ok(())
    }

    pub(super) fn db(&self) -> &DatabaseConnection {
        &self.db
    }

    fn root(&self) -> PathBuf {
        ProjectFiles::AppData.root(&self.data_dir)
    }

    fn lock(&self, owner: Owner) -> Arc<Lock<()>> {
        let mut locks = self.locks.lock();
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(&owner).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Lock::new(()));
        locks.insert(owner, Arc::downgrade(&lock));
        lock
    }

    fn try_lease_of(&self, owner: Owner) -> Option<Lease> {
        let lock = self.lock(owner).try_lock_owned().ok()?;
        Some(Lease { owner, _lock: lock })
    }

    /// The right to the disk of `deployed`, unless someone has it.
    pub fn try_lease(&self, deployed: &Deployed) -> Option<Lease> {
        self.try_lease_of(Owner::of(deployed))
    }

    /// The right to the disk of production of `project`, unless someone has it.
    pub(super) fn try_lease_production(&self, project: ProjectId) -> Option<Lease> {
        self.try_lease_of(Owner::Production(project))
    }

    pub(super) async fn lease_production(&self, project: ProjectId) -> Lease {
        let owner = Owner::Production(project);
        let lock = self.lock(owner).lock_owned().await;
        Lease { owner, _lock: lock }
    }

    /// The right to change the data of `project`, unless someone does.
    pub(super) fn try_change(&self, project: ProjectId) -> Option<Lease> {
        self.try_lease_of(Owner::Change(project))
    }

    /// Says what a change of the data of `project` does. The caller has the right to it.
    pub(super) fn say(&self, project: ProjectId, what: Option<&'static str>) {
        let mut changing = self.changing.lock();
        match what {
            Some(what) => changing.insert(project, what),
            None => changing.remove(&project),
        };
    }

    /// What changes the data of `project` at the moment, for people.
    pub(super) fn doing(&self, project: ProjectId) -> Option<&'static str> {
        self.changing.lock().get(&project).copied()
    }

    /// Tells a test that a change got so far. The server could end here.
    #[allow(clippy::unused_async, reason = "only tests wait")]
    pub(super) async fn step(&self, _name: &'static str) {
        #[cfg(test)]
        {
            let steps = self.steps.lock().clone();
            if let Some(steps) = steps {
                steps(_name).await;
            }
        }
    }

    /// The path of a new file in the directory of `project`, which goes with the result.
    pub(super) fn unfinished(
        &self,
        project: &typeid::ProjectId,
    ) -> std::io::Result<tempfile::TempPath> {
        let name = format!("{UNFINISHED}{}{DISK}", uuid::Uuid::now_v7().simple());
        tempfile::TempPath::try_from_path(self.dir_of(project).join(name))
    }

    pub(super) fn dir_of(&self, project: &typeid::ProjectId) -> PathBuf {
        ProjectFiles::AppData.dir(&self.data_dir, project)
    }

    /// Waits for the right to the disk of `deployed`.
    pub async fn lease(&self, deployed: &Deployed) -> Lease {
        let owner = Owner::of(deployed);
        let lock = self.lock(owner).lock_owned().await;
        Lease { owner, _lock: lock }
    }

    /// Whether the server's disk is too full for apps with data.
    pub async fn is_host_full(self: &Arc<Self>) -> anyhow::Result<bool> {
        let disks = self.clone();
        blocking(move || {
            // It can be a file system of its own.
            let root = disks.root();
            let dir = if root.try_exists()? {
                &root
            } else {
                &disks.data_dir
            };
            Ok((disks.free)(dir)? < MIN_FREE)
        })
        .await
    }

    /// The disk of `deployed`, whose program starts next. Makes one if that is right: `format` puts an empty file
    /// system on a new file. The inner error says to people why there is none.
    pub async fn open(
        self: &Arc<Self>,
        lease: &Lease,
        deployed: &Deployed,
        format: impl AsyncFnOnce(PathBuf) -> anyhow::Result<()>,
    ) -> anyhow::Result<Result<Disk, String>> {
        anyhow::ensure!(lease.owner == Owner::of(deployed), "a lease of another app");
        if !is_mounted(&self.db, &self.data_dir).await? {
            return Ok(Err(AWAY.to_owned()));
        }
        match lease.owner {
            Owner::Production(project) => self.open_production(project, deployed.id, format).await,
            Owner::Preview(id) => self.open_preview(deployed.project, id, format).await,
            Owner::Change(_) => anyhow::bail!("this is no right to a disk"),
        }
    }

    /// Backs up the data that `deployed` is about to get, if another version had it, and stores the backup before that.
    /// Both can take long, so the caller has the lease and nothing that others wait for. `say` hears what goes on. The
    /// inner error is for people.
    pub async fn prepare(
        &self,
        deployed: &Deployed,
        say: impl Fn(&'static str),
    ) -> anyhow::Result<Result<(), String>> {
        let Owner::Production(project) = Owner::of(deployed) else {
            return Ok(Ok(()));
        };
        let id = typeid::ProjectId::from_uuid(project.uuid());
        let row = project_app_data::Entity::find_by_id(id.clone());
        let row = row.one(&self.db).await?;
        let Some(row) = row.filter(|row| row.last_deployment != Some(deployed.id)) else {
            return Ok(Ok(()));
        };
        let is_there = is_mounted(&self.db, &self.data_dir).await?
            && self.dir_of(&id).join(&row.disk).try_exists()?;
        if !is_there {
            // [`Self::open`] says so.
            return Ok(Ok(()));
        }
        say("Storing the last backup of the data before this version gets it.");
        if let Err(why) = self.backups.store_before(&id).await {
            return Ok(Err(why));
        }
        say("Backing up the data before this version gets it.");
        self.step("backing up").await;
        // Its program may change the data in a way that the last one can't read.
        let next = Some(deployed.id);
        self.backups
            .before_change(&row, BackupKind::Change, next)
            .await
    }

    /// Notes that the program of `deployed` started with its data. Until then, that is what another version left. If the
    /// server ends in between, a rollback with the data from before gives what this version lost earlier.
    pub(super) async fn has_started(&self, deployed: &Deployed) -> Result<(), DbErr> {
        if let Owner::Production(project) = Owner::of(deployed) {
            let id = typeid::ProjectId::from_uuid(project.uuid());
            let started = "UPDATE project_app_data SET has_started = TRUE, ran_at = ?
                           WHERE project_id = ? AND last_deployment = ?";
            let of = [Utc::now().into(), id.as_str().into(), deployed.id.into()];
            self.db.execute_raw(statement(started, of)).await?;
        }
        Ok(())
    }

    /// The right to send the files of `project`, unless someone gets them already or too many others get theirs. What
    /// was packed for them takes the disk of the server until then.
    pub(super) fn try_send(&self, project: ProjectId) -> Option<Sending> {
        let mut sending = self.sending.lock();
        let is_free = sending.len() < SENT_AT_ONCE && sending.insert(project);
        is_free.then(|| Sending(self.sending.clone(), project))
    }

    /// The projects whose data is being replaced or deleted, with what goes on, for people.
    pub(super) fn all_changing(&self) -> Vec<(ProjectId, &'static str)> {
        let changing = self.changing.lock();
        changing.iter().map(|(id, what)| (*id, *what)).collect()
    }

    async fn open_production(
        &self,
        project: ProjectId,
        deployment: i64,
        format: impl AsyncFnOnce(PathBuf) -> anyhow::Result<()>,
    ) -> anyhow::Result<Result<Disk, String>> {
        let dir = self.dir(project);
        let id = typeid::ProjectId::from_uuid(project.uuid());
        let row = project_app_data::Entity::find_by_id(id.clone())
            .one(&self.db)
            .await?;
        let (disk, size_mib) = match row {
            Some(row) => {
                let path = dir.join(&row.disk);
                let size_mib = u32::try_from(row.size_mib)?;
                if !blocking(move || is_there(&path, size_mib)).await? {
                    return Ok(Err(MISSING.to_owned()));
                }
                // Nobody gets what another version stored without [`Self::prepare`].
                anyhow::ensure!(
                    row.last_deployment == Some(deployment),
                    "the data has no backup"
                );
                (row.disk, size_mib)
            }
            None => {
                let _making = self.making.lock().await;
                if !self.has_room_for(&self.db, DISK_MIB.into()).await? {
                    return Ok(Err(NO_ROOM.to_owned()));
                }
                let name = new_disk_name();
                make(dir.clone(), name.clone(), DISK_MIB, format).await?;
                // If this fails, the file is one that no row names.
                let row = project_app_data::ActiveModel {
                    project_id: Set(id.clone()),
                    disk: Set(name.clone()),
                    size_mib: Set(DISK_MIB.into()),
                    created_at: Set(Utc::now()),
                    ..Default::default()
                };
                let inserted =
                    project_app_data::Entity::insert(row).exec_without_returning(&self.db);
                inserted.await?;
                (name, DISK_MIB)
            }
        };
        let had = "UPDATE project_app_data SET last_deployment = ?1,
                       last_commit = (SELECT commit_id FROM site_deployments WHERE id = ?1)
                   WHERE project_id = ?2";
        let of = [deployment.into(), id.as_str().into()];
        self.db.execute_raw(statement(had, of)).await?;
        Ok(Ok(Disk {
            path: dir.join(disk),
            size_mib,
        }))
    }

    async fn open_preview(
        &self,
        project: ProjectId,
        id: i64,
        format: impl AsyncFnOnce(PathBuf) -> anyhow::Result<()>,
    ) -> anyhow::Result<Result<Disk, String>> {
        let made = "SELECT created_at FROM site_deployments WHERE id = ?";
        let made: Option<i64> = scalar(&self.db, made, [id.into()]).await?;
        let made = made.context("the deployment of the preview is gone")?;
        let (dir, name) = (self.dir(project), preview_name(id, made));
        let path = dir.join(&name);
        let disk = Disk {
            path: path.clone(),
            size_mib: PREVIEW_MIB,
        };
        // The time says which one was unused longest.
        if blocking(move || Ok(is_there(&path, PREVIEW_MIB)? && touch(&path)?)).await? {
            return Ok(Ok(disk));
        }
        let _making = self.making.lock().await;
        if !self.make_preview_room().await? {
            return Ok(Err(NO_PREVIEW_ROOM.to_owned()));
        }
        make(dir, name, PREVIEW_MIB, format).await?;
        Ok(Ok(disk))
    }

    fn dir(&self, project: ProjectId) -> PathBuf {
        let project = typeid::ProjectId::from_uuid(project.uuid());
        ProjectFiles::AppData.dir(&self.data_dir, &project)
    }

    /// The free space where the data is, in bytes.
    pub(super) async fn free(&self) -> anyhow::Result<u64> {
        let (root, free) = (self.root(), self.free.clone());
        blocking(move || Ok(free(&root)?)).await
    }

    /// Whether so many MiB more fit for production.
    pub(super) async fn has_room_for(
        &self,
        db: &impl ConnectionTrait,
        mib: i64,
    ) -> Result<bool, DbErr> {
        let taken = "SELECT coalesce(sum(size_mib), 0) FROM project_app_data";
        let taken: Option<i64> = scalar(db, taken, []).await?;
        let room = i64::from(self.budget_mib) * 3 / 4;
        Ok(taken.unwrap_or_default() + mib <= room)
    }

    /// Whether `project`, which has no disk, can go online with data. Apps that are online and that nobody opened
    /// yet have none either, but get one with their first visitor.
    pub(crate) async fn can_promise(
        &self,
        db: &impl ConnectionTrait,
        project: &typeid::ProjectId,
        size_mib: i64,
    ) -> Result<bool, DbErr> {
        let promised =
            "SELECT count(*) FROM site_environments e JOIN site_deployments d ON d.id = e.active_id
                        WHERE e.proposal_id IS NULL AND d.app ->> 'data' AND e.project_id <> ?
                            AND e.project_id NOT IN (SELECT project_id FROM project_app_data)";
        let promised: Option<i64> = scalar(db, promised, [project.as_str().into()]).await?;
        self.has_room_for(
            db,
            promised.unwrap_or_default() * i64::from(DISK_MIB) + size_mib,
        )
        .await
    }

    /// Deletes disks of previews that nobody uses, those unused longest first, until another one fits.
    async fn make_preview_room(&self) -> anyhow::Result<bool> {
        let most = (self.budget_mib / 4 / PREVIEW_MIB) as usize;
        let root = self.root();
        let found = blocking(move || list(&root)).await?;
        let mut previews: Vec<(SystemTime, i64, PathBuf)> = Vec::new();
        for file in found {
            if let Kind::Preview { id, .. } = file.kind {
                previews.push((file.modified, id, file.path));
            }
        }
        previews.sort_unstable();
        let mut left = previews.len();
        for (_, id, path) in previews {
            if left < most {
                break;
            }
            if let Some(_lease) = self.try_lease_of(Owner::Preview(id)) {
                blocking(move || remove(&path)).await?;
                left -= 1;
            }
        }
        Ok(left < most)
    }
}

/// Whether `app-data/` is that of this database: it has its mark. It gets one if no data was ever stored. If not, a
/// file system of its own may not be mounted, so nobody may make or delete anything there, nor take what is missing
/// for lost.
pub(crate) async fn is_mounted(db: &DatabaseConnection, data_dir: &Path) -> anyhow::Result<bool> {
    let (pool, root) = (
        db.get_sqlite_connection_pool(),
        ProjectFiles::AppData.root(data_dir),
    );
    if store_id::is_marked(pool, &root).await? {
        return Ok(true);
    }
    if has_rows(db).await? {
        tracing::error!(
            path = %root.display(),
            "this directory, which has the data of apps, is not that of this database. If it has a file system of its \
             own, that may not be mounted. Until it is, no app with data starts, and none has a backup"
        );
        return Ok(false);
    }
    make_root(db, data_dir).await?;
    Ok(true)
}

/// Makes `app-data/` with its mark.
pub(super) async fn make_root(db: &DatabaseConnection, data_dir: &Path) -> anyhow::Result<()> {
    let root = ProjectFiles::AppData.root(data_dir);
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    store_id::mark(db.get_sqlite_connection_pool(), &root).await
}

async fn has_rows(db: &DatabaseConnection) -> Result<bool, DbErr> {
    let any = "SELECT 1 WHERE EXISTS (SELECT 1 FROM project_app_data)
                   OR EXISTS (SELECT 1 FROM project_app_backups)";
    exists(db, any, []).await
}

/// A name that no other disk has.
pub(super) fn new_disk_name() -> String {
    format!("{}{DISK}", uuid::Uuid::now_v7().simple())
}

/// Why `app` can't run in production of `project`, or in its previews, as far as its data goes.
pub(super) async fn refusal(
    db: &impl ConnectionTrait,
    disks: Option<&Disks>,
    project: &typeid::ProjectId,
    app: &App,
    preview: bool,
) -> Result<Option<String>, DbErr> {
    if !app.data {
        return Ok(None);
    }
    let Some(disks) = disks else {
        return Ok(Some(REFUSAL.to_owned()));
    };
    let has_one = "SELECT 1 FROM project_app_data WHERE project_id = ?";
    let fits = preview
        || exists(db, has_one, [project.as_str().into()]).await?
        || disks.can_promise(db, project, DISK_MIB.into()).await?;
    Ok((!fits).then(|| NO_ROOM.to_owned()))
}

/// The time is in it as an older database that came back gives the IDs after its last one again.
fn preview_name(id: i64, created_at: i64) -> String {
    format!("{PREVIEW}{id}-{created_at}{DISK}")
}

/// What a file is, by its name.
#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Unfinished,
    Preview {
        id: i64,
        created_at: i64,
    },
    /// The mark beside a disk.
    Stray,
    /// Also one that nobody knows.
    Production,
}

impl Kind {
    fn of(name: &str) -> Self {
        if name.starts_with(UNFINISHED) {
            return Self::Unfinished;
        }
        if name.ends_with(STRAY) {
            return Self::Stray;
        }
        let preview = name.strip_prefix(PREVIEW);
        let preview = preview.and_then(|name| name.strip_suffix(DISK)?.split_once('-'));
        match preview.map(|(id, created_at)| (id.parse(), created_at.parse())) {
            Some((Ok(id), Ok(created_at))) => Self::Preview { id, created_at },
            _ => Self::Production,
        }
    }
}

struct Found {
    /// That of the project's directory.
    project: String,
    name: String,
    path: PathBuf,
    kind: Kind,
    modified: SystemTime,
}

/// Every file in the directories of the projects in `root`.
fn list(root: &Path) -> anyhow::Result<Vec<Found>> {
    let mut found = Vec::new();
    let projects = match std::fs::read_dir(root) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(found),
        projects => projects.with_context(|| format!("could not list {}", root.display()))?,
    };
    for project in projects {
        let project = project?;
        let name = project.file_name();
        // Such as the `lost+found` of a file system of its own, which nobody else may read.
        let is_project = (name.to_str()).is_some_and(|name| typeid::ProjectId::parse(name).is_ok());
        if !is_project || !project.file_type()?.is_dir() {
            continue;
        }
        let files = match std::fs::read_dir(project.path()) {
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            files => {
                files.with_context(|| format!("could not list {}", project.path().display()))?
            }
        };
        for file in files {
            let file = file?;
            let meta = match file.metadata() {
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                meta => meta?,
            };
            if !meta.is_file() {
                continue;
            }
            let name = file.file_name().to_string_lossy().into_owned();
            found.push(Found {
                project: project.file_name().to_string_lossy().into_owned(),
                kind: Kind::of(&name),
                name,
                path: file.path(),
                modified: meta.modified()?,
            });
        }
    }
    Ok(found)
}

pub(super) fn remove(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        removed => removed.with_context(|| format!("could not delete {}", path.display())),
    }
}

/// Whether the disk `path` is there. It grows to `size_mib` if it is smaller, and never shrinks.
fn is_there(path: &Path, size_mib: u32) -> anyhow::Result<bool> {
    let file = match File::options().write(true).open(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        file => file.with_context(|| format!("could not open {}", path.display()))?,
    };
    let size = u64::from(size_mib) << 20;
    if file.metadata()?.len() < size {
        file.set_len(size)?;
        file.sync_all()?;
    }
    Ok(true)
}

fn touch(path: &Path) -> anyhow::Result<bool> {
    let file = File::options().write(true).open(path)?;
    file.set_times(FileTimes::new().set_modified(SystemTime::now()))?;
    Ok(true)
}

/// A new file in `dir` that is not finished.
pub(super) fn new_file(dir: &Path) -> anyhow::Result<tempfile::NamedTempFile> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let mut builder = tempfile::Builder::new();
    Ok(builder.prefix(UNFINISHED).suffix(DISK).tempfile_in(dir)?)
}

/// [`copy_disk`] to the new file `to`, which is on the disk of the server then. The thread has `to` meanwhile: if this is
/// dropped, the file goes only once nobody can make it any more.
pub(super) async fn copy_to(
    from: File,
    to: tempfile::TempPath,
) -> anyhow::Result<tempfile::TempPath> {
    blocking(move || {
        copy_disk(&from, &to)?;
        File::open(&to)?.sync_all()?;
        Ok(to)
    })
    .await
}

/// Gives the finished file `from` its name `to`, which nothing has yet. Both outlast a power cut then.
pub(super) fn place(from: tempfile::TempPath, to: &Path) -> anyhow::Result<()> {
    File::open(&from)?.sync_all()?;
    from.persist_noclobber(to)?;
    // The name, and those of the directories above it, which may be new.
    for dir in to.ancestors().skip(1).take(3) {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Lets the empty file `to` have the bytes of `from`, without a copy. Whether the file system can do that.
#[cfg(target_os = "linux")]
pub(super) fn share(from: &File, to: &File) -> bool {
    use std::os::fd::AsRawFd as _;

    // SAFETY: both are open files.
    unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONE, from.as_raw_fd()) == 0 }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn share(_: &File, _: &File) -> bool {
    false
}

/// Takes the lock of the disk `path` that Playpen holds for each machine. With the lease alone, a machine whose start
/// was given up can still be ending, and write.
pub(super) async fn lock_disk(path: &Path) -> anyhow::Result<File> {
    let file = File::open(path)?;
    let deadline = tokio::time::Instant::now() + LOCK_LIMIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(error).context("lock the disk"),
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "a virtual machine still has {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Copies the disk `from`, which nobody writes to, to the new file `to`. Holes stay holes.
pub(crate) fn copy_disk(from: &File, to: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::{FileExt as _, OpenOptionsExt as _};

    let to = (File::options().write(true).create_new(true).mode(0o600)).open(to)?;
    if share(from, &to) {
        return Ok(());
    }
    let size = from.metadata()?.len();
    to.set_len(size)?;
    each_piece(from, size, |offset, piece| to.write_all_at(piece, offset))
}

/// Makes the disk `name` in `dir`. It has that name only once it is formatted and will outlast a power cut.
async fn make(
    dir: PathBuf,
    name: String,
    size_mib: u32,
    format: impl AsyncFnOnce(PathBuf) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let file = {
        let dir = dir.clone();
        blocking(move || {
            let file = new_file(&dir)?;
            file.as_file().set_len(u64::from(size_mib) << 20)?;
            Ok(file)
        })
        .await?
    };
    format(file.path().to_owned()).await?;
    blocking(move || place(file.into_temp_path(), &dir.join(name))).await
}

pub(super) fn free_space(dir: &Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt as _;

    let dir = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `dir` ends with NUL, and `stats` is only read once the call has filled it in.
    let stats = unsafe {
        if libc::statvfs(dir.as_ptr(), stats.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        stats.assume_init()
    };
    #[allow(clippy::unnecessary_cast, reason = "the types differ between systems")]
    Ok(stats.f_bavail as u64 * stats.f_frsize as u64)
}

/// Every hour, [`sweep`]s.
pub(crate) fn spawn_janitor(state: AppState) {
    state.every(SWEEP, |state| async move {
        if let Err(error) = sweep(&state, SystemTime::now()).await {
            tracing::warn!("could not look for disks that no app needs: {error:#}");
        }
    });
}

/// Deletes what a server that stopped had not finished. Only before the first app starts.
pub(crate) async fn remove_unfinished(data_dir: &Path) -> anyhow::Result<()> {
    let root = ProjectFiles::AppData.root(data_dir);
    blocking(move || {
        let found = list(&root)?.into_iter();
        for file in found.filter(|file| file.kind == Kind::Unfinished) {
            remove(&file.path)?;
        }
        Ok(())
    })
    .await
}

/// Deletes the disks of previews that are gone, and those of production that no row has named for
/// [`STRAY_KEPT`].
pub(crate) async fn sweep(state: &AppState, now: SystemTime) -> anyhow::Result<()> {
    #[derive(FromQueryResult)]
    struct Named {
        project_id: String,
        disk: String,
    }
    state.registry.storage().drop_lost_backups().await?;
    let root = ProjectFiles::AppData.root(&state.data_dir);
    // Before the rows: a file gets its row after its name.
    let listed = root.clone();
    let found = blocking(move || list(&listed)).await?;
    if found.is_empty() || !is_mounted(&state.db, &state.data_dir).await? {
        return Ok(());
    }
    let named = statement("SELECT project_id, disk FROM project_app_data", []);
    let named = Named::find_by_statement(named).all(&state.db).await?;
    let mut named: HashSet<(String, String)> = (named.into_iter())
        .map(|named| (named.project_id, named.disk))
        .collect();
    let waiting =
        project_app_backup::Entity::find().filter(project_app_backup::Column::VerifiedAt.is_null());
    let waiting = waiting.all(&state.db).await?.into_iter();
    named.extend(waiting.map(|row| (row.project_id.to_string(), copy_name(&row.id))));
    let ids: Vec<i64> = (found.iter())
        .filter_map(|file| match file.kind {
            Kind::Preview { id, .. } => Some(id),
            _ => None,
        })
        .collect();
    let there = "SELECT id || '-' || created_at FROM site_deployments
                 WHERE id IN (SELECT value FROM json_each(?))";
    let there: Vec<String> = column(
        &state.db,
        there,
        [serde_json::json!(ids).to_string().into()],
    )
    .await?;
    let there: HashSet<String> = there.into_iter().collect();
    let disks = state.apps.as_ref().and_then(|apps| apps.disks());
    for file in found {
        match file.kind {
            Kind::Unfinished => {}
            Kind::Preview { id, created_at } => {
                if there.contains(&format!("{id}-{created_at}")) {
                    continue;
                }
                // One that still runs goes the next time.
                let lease = disks.map(|disks| disks.try_lease_of(Owner::Preview(id)));
                if matches!(lease, Some(None)) {
                    continue;
                }
                blocking(move || remove(&file.path)).await?;
            }
            Kind::Stray => {
                // Its disk went, or has its row again.
                let disk = file.name.trim_end_matches(STRAY).to_owned();
                let is_named = named.contains(&(file.project, disk));
                blocking(move || {
                    if is_named || !file.path.with_extension("").try_exists()? {
                        remove(&file.path)?;
                    }
                    Ok(())
                })
                .await?;
            }
            Kind::Production => {
                if named.contains(&(file.project, file.name)) {
                    continue;
                }
                blocking(move || remove_stray(&file.path, now)).await?;
            }
        }
    }
    Ok(())
}

/// Marks the disk `path`, which no row names, or deletes it if the mark is old enough.
fn remove_stray(path: &Path, now: SystemTime) -> anyhow::Result<()> {
    let mut mark = path.as_os_str().to_owned();
    mark.push(STRAY);
    let mark = PathBuf::from(mark);
    let since = match std::fs::metadata(&mark) {
        Ok(meta) => meta.modified()?,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            tracing::warn!(
                path = %path.display(),
                "no project has this disk with the data of an app; it is deleted in 7 days. If the database came \
                 back from a backup, the disk may be newer"
            );
            let file = File::create_new(&mark)?;
            file.set_times(FileTimes::new().set_modified(now))?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    if now.duration_since(since).is_ok_and(|age| age >= STRAY_KEPT) {
        tracing::warn!(path = %path.display(), "deleting a disk that no project has had for 7 days");
        remove(path)?;
        remove(&mark)?;
    }
    Ok(())
}
