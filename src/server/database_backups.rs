//! Backups of `shelter.db` in the store ([`backup_store`]). Without that file, nothing else in the store is worth
//! anything: it says which project has which packs, and it has the keys of the backups of apps.
//!
//! Every hour, [`DatabaseBackups::pass`] makes one:
//!
//! 1. Its number is written down. Packs that go from then on stay in the store for it ([`KEPT`]).
//! 2. `VACUUM INTO` copies the database as of one moment. No writer waits for that.
//! 3. The copy goes into the store, encrypted, and the index last. Only then it counts.
//! 4. Those go that newer ones replace ([`superfluous`]).
//!
//! Once a day, it also reads the newest one back and tests it like a restore would. Admins see what fails
//! ([`overdue`]).
//!
//! The table `shelter_database_backups` follows the store, not the other way round ([`DatabaseBackups::compare`]): the
//! server can end between the two. As long as a backup has a row, the packs stay that it names. So a row goes only after
//! a look that the store is there at all, and that of this database ([`Storage::check_owner`]).
//!
//! A database that someone put back by hand knows nothing of the newest backups, nor of what these need. The server
//! doesn't start with one ([`DatabaseBackups::check_is_newest`]), unless an admin says that it is the right one
//! ([`skip_newer`]).
//!
//! [`KEPT`]: crate::server::storage::KEPT

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use chrono::DateTime;
use parking_lot::Mutex;
use treat::assets::sqlx;
use treat::assets::sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqlitePool};
use treat::assets::sqlx::{ConnectOptions as _, Connection as _};
use treat::sqlite::WriteTx;

use crate::server::app_backups::Broken;
#[cfg(test)]
use crate::server::app_data::Steps;
use crate::server::app_data::{Free, MIN_FREE, free_space};
use crate::server::background::Background;
use crate::server::backup_store::{BackupStore, DATABASE, FILE, Name};
use crate::server::ci_cache::blocking;
use crate::server::secrets::SecretVault;
use crate::server::storage::{Storage, now_millis};
use crate::server::store_id::{self, TakeOver};
use crate::server::stored_files::Asset;

const MINUTE: i64 = 60 * 1000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

/// How many of the newest stay in any case.
const NEWEST: usize = 4;
/// For so many days, the newest one of each day stays that passed the test. Not longer: a deleted project is gone 7
/// days after someone ordered that, and an older backup would not know of the order.
const DAYS: i64 = 7;
/// How long after a failure the next try comes.
const RETRY: i64 = 5 * MINUTE;
/// The time between two is at least so many times what the last one took, so that a slow line has room for others. But
/// never more than a day: the clock can have been set meanwhile.
const REST: i64 = 5;
/// Admins have to look once no backup was made for so many times the time between two, or none was tested for so long.
const MISSED: i64 = 3;
const UNTESTED: i64 = 2 * DAY;

/// How the directory starts, beside the database, that has a copy of it.
const COPY: &str = ".database-copy-";

/// The time in milliseconds since the epoch.
type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Makes, tests and deletes the backups of the database of this server.
pub struct DatabaseBackups {
    storage: Arc<Storage>,
    vault: Arc<SecretVault>,
    /// The minutes between two. With 0, it makes none, and the old ones go when they are [`DAYS`] old.
    minutes: u32,
    /// From when until when nothing is tried, after a failure.
    pause: Mutex<std::ops::Range<i64>>,
    /// How long the last one took, in milliseconds.
    took: AtomicI64,
    /// Whether the table was compared with the store since the start.
    is_compared: AtomicBool,
    pub(crate) clock: Clock,
    pub(crate) free: Free,
    /// Bytes of a part in the store, if not the usual ones.
    #[cfg(test)]
    pub(crate) part: usize,
    /// Sees each step of a backup.
    #[cfg(test)]
    pub(crate) steps: Mutex<Option<Steps>>,
}

/// A row of `shelter_database_backups`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub number: i64,
    pub name: String,
    pub made_at: i64,
    /// `None` until all of it is in the store, and once it has to go.
    pub bytes: Option<i64>,
    pub tested_at: Option<i64>,
    /// Why it failed the test. If it passed, what the test found that is wrong with this server.
    pub error: Option<String>,
    /// It has to go. What is left of it in the store is no backup.
    pub is_deleted: bool,
}

impl Row {
    fn name(&self) -> anyhow::Result<Name> {
        Name::parse(&self.name).context("a backup has a wrong name")
    }

    fn is_complete(&self) -> bool {
        self.bytes.is_some()
    }

    fn is_broken(&self) -> bool {
        self.error.is_some() && self.tested_at.is_none()
    }
}

/// The row of `shelter_backup_state`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct State {
    pub last_number: i64,
    pub minutes: i64,
    pub failing_since: Option<i64>,
    pub error: Option<String>,
}

impl DatabaseBackups {
    pub fn new(storage: Arc<Storage>, vault: Arc<SecretVault>, minutes: u32) -> Self {
        Self {
            storage,
            vault,
            minutes,
            pause: Mutex::default(),
            took: AtomicI64::new(0),
            is_compared: AtomicBool::new(false),
            clock: Arc::new(now_millis),
            free: Arc::new(free_space),
            #[cfg(test)]
            part: 16 << 20,
            #[cfg(test)]
            steps: Mutex::default(),
        }
    }

    /// Looks every minute whether something is due, until the server stops. A backup that is cut off then is made again
    /// after the next start.
    pub fn spawn(self, background: &Background) {
        let (backups, stop) = (Arc::new(self), background.clone());
        background.every(Duration::from_secs(60), move || {
            let (backups, stop) = (backups.clone(), stop.clone());
            async move {
                let _ = stop.until_stop(backups.pass()).await;
            }
        });
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    /// Tells a test that a backup got so far. The server could end here.
    #[allow(clippy::unused_async, reason = "only tests wait")]
    async fn step(&self, _name: &'static str) {
        #[cfg(test)]
        {
            let steps = self.steps.lock().clone();
            if let Some(steps) = steps {
                steps(_name).await;
            }
        }
    }

    /// The backups in the store, after a look that it is that of this database.
    async fn store(&self) -> anyhow::Result<BackupStore> {
        self.storage.check_owner().await?;
        let store = store(&self.storage, self.vault.clone()).await?;
        #[cfg(test)]
        let store = store.with_part(self.part);
        Ok(store)
    }

    /// Fails if the store has a newer backup than this database knows: someone put an older copy of it back. The server
    /// would delete that backup, and what only it needs. One that the server made right before it ended is no newer one:
    /// its number was written down before it began.
    pub async fn check_is_newest(&self) -> anyhow::Result<()> {
        let Some((number, made_at)) = newer(&self.storage, self.vault.clone()).await? else {
            return Ok(());
        };
        bail!(
            "This shelter.db is older than its backup {number} of {}: someone put a copy back. The server would delete \
             what is newer, so it doesn't start. To get the backup, move shelter.db, shelter.db-wal and shelter.db-shm \
             elsewhere, and run `shelter-server restore`. If this older one is right, run `shelter-server adopt-store` \
             with the same options, and start again (docs/operations.md, \"After a loss\").",
            time(made_at)
        )
    }

    /// Does what is due. What fails is logged, and written down for the admins.
    pub async fn pass(&self) {
        if self.pause.lock().contains(&self.now()) {
            return;
        }
        let worked = self.work().await;
        let now = self.now();
        let error = worked.err().map(|error| {
            let why = format!("{error:#}");
            tracing::error!("the database has no new backup that works: {why}");
            // A damaged one is replaced the next time.
            if !error.is::<Broken>() {
                *self.pause.lock() = now..now + RETRY;
            }
            why
        });
        if let Err(error) = self.note(now, error).await {
            tracing::error!("could not write down the state of the backups: {error:#}");
        }
    }

    /// Writes down whether all is well, if that is news.
    async fn note(&self, now: i64, error: Option<String>) -> anyhow::Result<()> {
        let rows = rows(&self.storage).await?;
        let newest = rows.iter().rfind(|row| row.is_complete());
        // Nothing was due, but the last test failed.
        let broken = newest.filter(|row| row.is_broken());
        let error = error.or_else(|| broken?.error.clone());
        let last = state(&self.storage).await?;
        let next = State {
            minutes: self.minutes.into(),
            failing_since: error.as_ref().map(|_| last.failing_since.unwrap_or(now)),
            error,
            ..last
        };
        if next == last {
            return Ok(());
        }
        let mut tx = self.storage.write_tx().await?;
        sqlx::query(
            "INSERT INTO shelter_backup_state (one, minutes, failing_since, error) VALUES (1, ?, ?, ?)
             ON CONFLICT DO UPDATE SET minutes = excluded.minutes, failing_since = excluded.failing_since,
                 error = excluded.error",
        )
        .bind(next.minutes)
        .bind(next.failing_since)
        .bind(next.error)
        .execute(&mut *tx)
        .await?;
        Ok(tx.commit().await?)
    }

    async fn work(&self) -> anyhow::Result<()> {
        let worked = match self.minutes {
            0 => self.finish().await,
            _ => self.make_and_test().await,
        };
        // Also if that failed: else the old ones pile up.
        let thinned = self.thin().await;
        worked.and(thinned)
    }

    async fn make_and_test(&self) -> anyhow::Result<()> {
        let started = self.now();
        let took = || self.took.store(self.now() - started, Ordering::Relaxed);
        let rest = (REST * self.took.load(Ordering::Relaxed)).min(DAY);
        let every = rest.max(i64::from(self.minutes) * MINUTE);
        if is_due(&rows(&self.storage).await?, every, started) {
            self.make().await?;
            took();
        }
        if let Some(row) = untested(&rows(&self.storage).await?, self.now()) {
            self.test(row).await?;
            took();
        }
        Ok(())
    }

    /// Finishes what the last server was making or deleting when it ended, or what failed. Where new ones are made, that
    /// happens before each.
    async fn finish(&self) -> anyhow::Result<()> {
        let is_done = self.is_compared.load(Ordering::Relaxed)
            && rows(&self.storage).await?.iter().all(Row::is_complete);
        if !is_done {
            self.compare(&self.store().await?).await?;
        }
        Ok(())
    }

    /// Makes a backup now.
    pub(crate) async fn make(&self) -> anyhow::Result<()> {
        let store = self.store().await?;
        let last = self.compare(&store).await?;
        let dir = self.workspace().await?;
        let data_dir = self.storage.local_dir().to_owned();
        // The file itself lacks what is only in the log beside it.
        let size = "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()";
        let size: i64 = sqlx::query_scalar(size)
            .fetch_one(self.storage.pool())
            .await?;
        self.check_room(size.unsigned_abs(), true).await?;
        let next = last.checked_add(1).context("there is no higher number")?;
        let (name, made_at) = (Name::new(next)?, self.now());
        self.begin(&name, made_at).await?;
        self.step("numbered").await;
        let copy = dir.path().join(FILE);
        copy_database(self.storage.pool(), &copy).await?;
        self.step("copied").await;
        let backup = store.write(&name, made_at, copy, data_dir).await?;
        self.step("sent").await;
        self.storage.check_owner().await?;
        store.finish(&name, &backup).await?;
        self.step("indexed").await;
        let mut tx = self.storage.write_tx().await?;
        let counted =
            "UPDATE shelter_database_backups SET bytes = ? WHERE number = ? AND is_deleted = 0";
        let counted = sqlx::query(counted)
            .bind(i64::try_from(backup.bytes)?)
            .bind(name.number)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if counted.rows_affected() == 0 {
            // Someone deleted all of them, and this one may have what they wanted to get rid of.
            BackupStore::remove(store.files(), &name).await?;
        }
        Ok(())
    }

    /// Writes down that the backup `name` begins. From now on, the packs stay that it may name.
    async fn begin(&self, name: &Name, made_at: i64) -> anyhow::Result<()> {
        let mut tx = self.storage.write_tx().await?;
        set_last_number(&mut tx, name.number).await?;
        insert(&mut tx, name, made_at, None).await?;
        Ok(tx.commit().await?)
    }

    /// Makes the table say what the store has, and deletes there what is not finished, or has to go. Gives the last
    /// number that any backup had.
    async fn compare(&self, store: &BackupStore) -> anyhow::Result<i64> {
        let files = store.files();
        let found = BackupStore::find(files).await?;
        let rows = rows(&self.storage).await?;
        let listed: BTreeSet<String> = found.complete.iter().map(Name::to_string).collect();
        let is_gone = |row: &&Row| !listed.contains(&row.name);
        // One list is not enough to say so: the packs would go, too.
        let mut unlisted: BTreeSet<Name> = found.unfinished.iter().cloned().collect();
        for row in rows.iter().filter(is_gone) {
            unlisted.insert(row.name()?);
        }
        if !unlisted.is_empty() {
            self.storage.check_owner().await?;
        }
        for name in &unlisted {
            ensure!(
                !store.has_index(name).await?,
                "{} doesn't list the backup {name}, though it is there",
                files.location()
            );
        }
        for row in rows.iter().filter(is_gone) {
            if row.is_complete() {
                tracing::error!(
                    "the backup {} of the database is gone from the store",
                    row.name
                );
            }
            forget(&self.storage, &row.name).await?;
        }
        for name in &found.unfinished {
            BackupStore::remove(files, name).await?;
        }
        files.remove_unfinished(DATABASE).await?;
        let mut last = state(&self.storage).await?.last_number;
        for name in &found.complete {
            let row = rows.iter().find(|row| row.name == name.to_string());
            match row {
                Some(row) if row.is_deleted => {
                    delete(&self.storage, name).await?;
                    continue;
                }
                Some(row) if row.is_complete() => continue,
                _ => {}
            }
            // The server ended right after it finished this one, or an admin took a database that is older than it. A row
            // stays as it is until the next one is written, or the packs would go in between.
            match store.index(name).await {
                Ok(backup) => {
                    let mut tx = self.storage.write_tx().await?;
                    let bytes = i64::try_from(backup.bytes)?;
                    insert(&mut tx, name, backup.made_at, Some(bytes)).await?;
                    tx.commit().await?;
                    last = last.max(name.number);
                }
                Err(error) if error.is::<Broken>() => {
                    tracing::warn!(
                        "the store has a backup {name} of the database that can't be used: {error:#}"
                    );
                    if let Some(row) = row {
                        forget(&self.storage, &row.name).await?;
                    }
                }
                Err(error) => return Err(error),
            }
        }
        self.is_compared.store(true, Ordering::Relaxed);
        Ok(last)
    }

    /// Deletes the backups that newer ones replace.
    async fn thin(&self) -> anyhow::Result<()> {
        let rows = rows(&self.storage).await?;
        let mut gone = superfluous(&rows, self.now(), i64::from(self.minutes) * MINUTE);
        let taken = TakeOver::read(self.storage.pool()).await?;
        if taken.is_recent(self.now()) {
            gone.retain(|row| row.number > taken.last_number);
        }
        if gone.is_empty() {
            return Ok(());
        }
        self.storage.check_owner().await?;
        for row in gone {
            let mut tx = self.storage.write_tx().await?;
            sqlx::query(
                "UPDATE shelter_database_backups SET bytes = NULL, is_deleted = 1 WHERE number = ?",
            )
            .bind(row.number)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            delete(&self.storage, &row.name()?).await?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn test_newest(&self) -> anyhow::Result<()> {
        let rows = rows(&self.storage).await?;
        let newest = rows.iter().rfind(|row| row.is_complete());
        self.test(newest.context("there is none")?).await
    }

    #[cfg(test)]
    pub(crate) async fn unpack_newest(&self, to: std::path::PathBuf) -> anyhow::Result<()> {
        let rows = rows(&self.storage).await?;
        let newest = rows.iter().rfind(|row| row.is_complete());
        let name = newest.context("there is none")?.name()?;
        let store = self.store().await?;
        let backup = store.index(&name).await?;
        store.unpack(&name, &backup, to).await
    }

    /// Tests the backup of `row` and writes down the result. Fails if it could not be restored.
    async fn test(&self, row: &Row) -> anyhow::Result<()> {
        let tested = self.examine(row).await;
        let (tested_at, found) = match &tested {
            Ok(found) => (Some(self.now()), found.clone()),
            Err(error) if error.is::<Broken>() => {
                // One that went away looks as if files were missing.
                self.storage.check_owner().await?;
                (None, Some(format!("{error:#}")))
            }
            // That says nothing about the backup, only about the way to it.
            Err(_) => return tested.map(drop),
        };
        let mut tx = self.storage.write_tx().await?;
        sqlx::query(
            "UPDATE shelter_database_backups SET tested_at = ?, error = ? WHERE number = ?",
        )
        .bind(tested_at)
        .bind(found)
        .bind(row.number)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        tested.map(drop)
    }

    /// Reads the backup of `row` from the store and looks whether it could be restored. The error is [`Broken`] if not.
    /// If this server itself lacks files, no backup can be better, and the result says so.
    async fn examine(&self, row: &Row) -> anyhow::Result<Option<String>> {
        let store = self.store().await?;
        let name = row.name()?;
        let backup = store.index(&name).await?;
        self.check_room(backup.unpacked, false).await?;
        let dir = self.workspace().await?;
        let to = dir.path().to_owned();
        store.unpack(&name, &backup, to).await?;
        let database = dir.path().join(FILE);
        let id = store_id::load_or_create(self.storage.pool()).await?;
        let needed = look_through(&database, &id, self.now()).await;
        let lacking = self
            .storage
            .files()
            .lacking(needed.context(Broken)?)
            .await?;
        let (mut of_backup, mut of_server) = (BTreeSet::new(), BTreeSet::new());
        for asset in lacking {
            match is_needed_now(self.storage.pool(), &asset).await? {
                true => of_server.insert(asset.project),
                false => of_backup.insert(asset.project),
            };
        }
        if !of_backup.is_empty() {
            let why = anyhow::anyhow!("files are gone that it needs: {}", list(&of_backup));
            return Err(why.context(Broken));
        }
        Ok((!of_server.is_empty()).then(|| {
            format!(
                "files of projects are gone from the store: {}",
                list(&of_server)
            )
        }))
    }

    /// A new directory for a copy of the database, which only this user can open. It goes with the result.
    async fn workspace(&self) -> anyhow::Result<tempfile::TempDir> {
        let data_dir = self.storage.local_dir().to_owned();
        remove_unfinished(&data_dir).await?;
        blocking(move || Ok(tempfile::Builder::new().prefix(COPY).tempdir_in(data_dir)?)).await
    }

    /// Whether `size` bytes more fit beside the database, and with `stored` as many in the store, if that is on a disk of
    /// this machine.
    async fn check_room(&self, size: u64, stored: bool) -> anyhow::Result<()> {
        let assets = self.storage.assets_dir().filter(|_| stored);
        check_room(&self.free, self.storage.local_dir(), assets, size).await
    }
}

/// Whether `size` bytes more fit into `data_dir`, and into `assets`, if that is given.
pub(crate) async fn check_room(
    free: &Free,
    data_dir: &Path,
    assets: Option<&Path>,
    size: u64,
) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    let (free, data_dir) = (free.clone(), data_dir.to_owned());
    let assets = assets.map(Path::to_owned);
    blocking(move || {
        let device = |path: &Path| path.metadata().map(|meta| meta.dev());
        let mut needed = vec![(data_dir, size)];
        if let Some(assets) = assets {
            match device(&assets)? == device(&needed[0].0)? {
                true => needed[0].1 += size,
                false => needed.push((assets, size)),
            }
        }
        for (dir, needed) in needed {
            ensure!(
                free(&dir)? >= needed + MIN_FREE,
                "the disk of {} has no room for a copy of the database: that needs {} MiB, and 1 GiB has to stay \
                 free",
                dir.display(),
                needed.div_ceil(1 << 20)
            );
        }
        Ok(())
    })
    .await
}

/// `projects` for people.
pub(crate) fn list(projects: &BTreeSet<String>) -> String {
    let projects: Vec<&str> = projects.iter().map(String::as_str).collect();
    projects.join(", ")
}

/// Deletes the copies of the database that a server left behind when it was killed.
pub(crate) async fn remove_unfinished(data_dir: &Path) -> anyhow::Result<()> {
    remove_dirs(data_dir, COPY).await
}

/// Deletes the directories in `data_dir` that start with `prefix`.
pub(crate) async fn remove_dirs(data_dir: &Path, prefix: &'static str) -> anyhow::Result<()> {
    let data_dir = data_dir.to_owned();
    blocking(move || {
        for entry in std::fs::read_dir(&data_dir)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(prefix) {
                std::fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(())
    })
    .await
}

/// Copies the database of `pool` into the new file `to`, as it is at one moment. Others write meanwhile.
async fn copy_database(pool: &SqlitePool, to: &Path) -> anyhow::Result<()> {
    let to = to
        .to_str()
        .context("the path of the data directory is no text")?;
    // One of its own, as the copy keeps it for long. That it is slow is no news.
    let options = SqliteConnectOptions::clone(&pool.connect_options()).disable_statement_logging();
    let mut connection = SqliteConnection::connect_with(&options).await?;
    let copy = sqlx::query("VACUUM INTO ?").bind(to);
    copy.execute(&mut connection)
        .await
        .context("copy the database")?;
    Ok(connection.close().await?)
}

/// Checks the copy `file` of the database of the store `store_id`, and gives the files that it needs from there. Those of
/// projects that are due to be deleted by `now`, and of their subprojects, don't count: they may be deleted already.
pub(crate) async fn look_through(
    file: &Path,
    store_id: &str,
    now: i64,
) -> anyhow::Result<Vec<Asset>> {
    let options = SqliteConnectOptions::new()
        .filename(file)
        .read_only(true)
        .immutable(true)
        .disable_statement_logging();
    let mut copy = SqliteConnection::connect_with(&options).await?;
    let found: String = sqlx::query_scalar("PRAGMA integrity_check(1)")
        .fetch_one(&mut copy)
        .await?;
    ensure!(found == "ok", "its database is damaged: {found}");
    let id = "SELECT id FROM shelter_store";
    let id: Option<String> = sqlx::query_scalar(id).fetch_optional(&mut copy).await?;
    ensure!(
        id.as_deref() == Some(store_id),
        "its database is of another store"
    );
    let needed: Vec<(String, String, String, Option<String>, Option<i64>)> = sqlx::query_as(
        "WITH needed (project_id, digest) AS (
             SELECT project_id, pack_id FROM shelter_packs WHERE published = 1 AND retired_at IS NULL
             UNION SELECT project_id, archive_id FROM shelter_archives)
         SELECT p.path, lower(hex(n.project_id)), n.digest, a.upload, a.size
         FROM needed n JOIN shelter_projects p ON p.project_id = n.project_id
         LEFT JOIN treat_assets a ON a.namespace = lower(hex(n.project_id)) AND a.digest = n.digest
         WHERE NOT EXISTS (
             SELECT 1 FROM shelter_deletions d JOIN shelter_projects due ON due.project_id = d.project_id
             WHERE d.delete_at <= ? AND (p.path = due.path OR substr(p.path, 1, length(due.path) + 1) = due.path || '+'))",
    )
    .bind(now)
    .fetch_all(&mut copy)
    .await?;
    copy.close().await?;
    let needed = needed
        .into_iter()
        .map(|(project, namespace, digest, upload, size)| Asset {
            project,
            namespace,
            digest,
            upload,
            size: size.and_then(|size| u64::try_from(size).ok()),
        });
    Ok(needed.collect())
}

/// Whether the database of `pool` needs `asset`, too.
async fn is_needed_now(pool: &SqlitePool, asset: &Asset) -> anyhow::Result<bool> {
    let is_needed = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM shelter_packs
                        WHERE project_id = ?1 AND pack_id = ?2 AND published = 1 AND retired_at IS NULL)
             OR EXISTS (SELECT 1 FROM shelter_archives WHERE project_id = ?1 AND archive_id = ?2)",
    );
    let project = hex::decode(&asset.namespace)?;
    Ok(is_needed
        .bind(project)
        .bind(&asset.digest)
        .fetch_one(pool)
        .await?)
}

/// Writes down the backup `name`, also in the row that it has, unless it has to go.
async fn insert(
    tx: &mut WriteTx,
    name: &Name,
    made_at: i64,
    bytes: Option<i64>,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO shelter_database_backups (number, name, made_at, bytes) VALUES (?, ?, ?, ?)
         ON CONFLICT (name) DO UPDATE SET made_at = excluded.made_at, bytes = excluded.bytes WHERE is_deleted = 0
         ON CONFLICT DO NOTHING",
    )
    .bind(name.number)
    .bind(name.to_string())
    .bind(made_at)
    .bind(bytes)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The backups that the database knows, the oldest first.
pub(crate) async fn rows(storage: &Storage) -> anyhow::Result<Vec<Row>> {
    type Columns = (
        i64,
        String,
        i64,
        Option<i64>,
        Option<i64>,
        Option<String>,
        bool,
    );
    let rows: Vec<Columns> = sqlx::query_as(
        "SELECT number, name, made_at, bytes, tested_at, error, is_deleted FROM shelter_database_backups
         ORDER BY number",
    )
    .fetch_all(storage.pool())
    .await?;
    let row = |(number, name, made_at, bytes, tested_at, error, is_deleted)| Row {
        number,
        name,
        made_at,
        bytes,
        tested_at,
        error,
        is_deleted,
    };
    Ok(rows.into_iter().map(row).collect())
}

pub(crate) async fn state(storage: &Storage) -> anyhow::Result<State> {
    let state: Option<(i64, i64, Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT last_number, minutes, failing_since, error FROM shelter_backup_state",
    )
    .fetch_optional(storage.pool())
    .await?;
    Ok(state.map_or_else(
        State::default,
        |(last_number, minutes, failing_since, error)| State {
            last_number,
            minutes,
            failing_since,
            error,
        },
    ))
}

/// Whether a new one has to be made, with `every` milliseconds between two.
fn is_due(rows: &[Row], every: i64, now: i64) -> bool {
    let mut complete = rows.iter().rev().filter(|row| row.is_complete());
    let Some(newest) = complete.next() else {
        return true;
    };
    // A damaged one is replaced at once. If the next one is damaged, too, that doesn't help.
    let is_replaced = newest.is_broken() && !complete.next().is_some_and(Row::is_broken);
    // One from the future is not fresh: the clock went back.
    is_replaced || !(0..every).contains(&(now - newest.made_at))
}

/// The newest one, if the test of the day is due, and it didn't fail already.
fn untested(rows: &[Row], now: i64) -> Option<&Row> {
    let newest = rows.iter().rfind(|row| row.is_complete())?;
    let mut tested = rows.iter().filter_map(|row| row.tested_at);
    let is_tested = tested.any(|at| (0..DAY).contains(&(now - at)));
    (!is_tested && !newest.is_broken()).then_some(newest)
}

/// Those that can go: all but the newest [`NEWEST`], the newest one that passed the test, and the newest one of each of
/// the last [`DAYS`] that passed. `every` is the time between two. With 0, no new ones are made, and all go once they are
/// [`DAYS`] old.
///
/// The clock can have been wrong: one from the future goes once those of [`DAYS`] days are newer than it.
fn superfluous(rows: &[Row], now: i64, every: i64) -> Vec<&Row> {
    let complete: Vec<&Row> = rows.iter().filter(|row| row.is_complete()).collect();
    // A clock that is ahead for a moment makes none of them old: the newest ones say what time it is.
    let before = complete.iter().rev().nth(NEWEST - 1);
    let now = match before.filter(|_| every > 0) {
        Some(row) => now.min(row.made_at + NEWEST as i64 * every),
        None => now,
    };
    let is_old = |row: &Row| now - row.made_at >= DAYS * DAY;
    if every == 0 {
        return complete.into_iter().filter(|row| is_old(row)).collect();
    }
    let mut stay: BTreeSet<i64> = BTreeSet::new();
    stay.extend(complete.iter().rev().take(NEWEST).map(|row| row.number));
    let mut days = Vec::new();
    for row in complete.iter().rev().filter(|row| row.tested_at.is_some()) {
        let day = row.made_at.div_euclid(DAY);
        let is_one_of_days = days.len() < DAYS as usize && !days.contains(&day) && !is_old(row);
        if days.is_empty() || is_one_of_days {
            days.push(day);
            stay.insert(row.number);
        }
    }
    let gone = complete
        .into_iter()
        .filter(|row| !stay.contains(&row.number));
    gone.collect()
}

/// What an admin has to look at, if there is something.
pub(crate) fn overdue(rows: &[Row], state: &State, now: i64) -> Option<String> {
    if state.minutes == 0 {
        return None;
    }
    let why = state.error.as_deref().unwrap_or("the server doesn't run");
    // The clock can have been ahead.
    let past = |at: &i64| *at <= now;
    let mut complete = rows.iter().filter(|row| row.is_complete());
    let last = complete.clone().next_back().map(|row| row.made_at);
    if let Some(since) = last.filter(past).or(state.failing_since)
        && now - since >= MISSED * state.minutes * MINUTE
    {
        return Some(format!(
            "There is no new backup since {}: {why}",
            time(since)
        ));
    }
    let tested = complete.clone().rfind(|row| row.tested_at.is_some());
    let last = complete
        .clone()
        .rev()
        .filter_map(|row| row.tested_at)
        .find(past);
    // Without one that passed, the oldest that is there says little: those that fail go within hours.
    let since = last.or(state.failing_since);
    let since = since.or_else(|| complete.next().map(|row| row.made_at));
    if let Some(since) = since.filter(|since| now - since >= UNTESTED) {
        return Some(format!(
            "No backup passed a test since {}: {why}",
            time(since)
        ));
    }
    tested.and_then(|row| row.error.clone())
}

/// Deletes all backups of the database, and lets the packs go that only these needed. One that the server makes at the
/// moment is given up. Gives how many there were.
pub(crate) async fn delete_all(storage: &Storage) -> anyhow::Result<usize> {
    storage.check_owner().await?;
    let found = BackupStore::find(storage.files()).await?;
    let mut tx = storage.write_tx().await?;
    // If this is cut off, the server deletes the rest, and doesn't take it for backups that are whole.
    sqlx::query("UPDATE shelter_database_backups SET bytes = NULL, is_deleted = 1")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    for name in &found.complete {
        delete(storage, name).await?;
    }
    // One that the server makes right now keeps its row, so that also those files go that it writes after this.
    let mut unfinished = BTreeSet::from_iter(found.unfinished);
    for row in rows(storage).await?.iter().filter(|row| row.is_deleted) {
        unfinished.insert(row.name()?);
    }
    for name in &unfinished {
        BackupStore::remove(storage.files(), name).await?;
    }
    storage.release_kept().await?;
    Ok(found.complete.len())
}

/// How many backups of the database the store has, also those that this database doesn't know.
pub(crate) async fn count(storage: &Storage) -> anyhow::Result<usize> {
    storage.check_owner().await?;
    Ok(BackupStore::find(storage.files()).await?.complete.len())
}

/// Deletes the backup `name`, and then its row, so that its packs stay as long as it.
async fn delete(storage: &Storage, name: &Name) -> anyhow::Result<()> {
    BackupStore::remove(storage.files(), name).await?;
    forget(storage, &name.to_string()).await
}

/// Deletes the row of the backup `name`.
async fn forget(storage: &Storage, name: &str) -> anyhow::Result<()> {
    let mut tx = storage.write_tx().await?;
    sqlx::query("DELETE FROM shelter_database_backups WHERE name = ?")
        .bind(name)
        .execute(&mut *tx)
        .await?;
    Ok(tx.commit().await?)
}

/// The backups in the store of `storage`.
async fn store(storage: &Storage, vault: Arc<SecretVault>) -> anyhow::Result<BackupStore> {
    let id = store_id::load_or_create(storage.pool()).await?;
    Ok(BackupStore::new(storage.files().clone(), vault, id))
}

/// The number of the newest backup in the store, and when it was made, if the database of `storage` is older.
async fn newer(storage: &Storage, vault: Arc<SecretVault>) -> anyhow::Result<Option<(i64, i64)>> {
    let last = state(storage).await?.last_number;
    let store = store(storage, vault).await?;
    let mut found = BackupStore::find(store.files()).await?.complete;
    found.retain(|name| name.number > last);
    let newest = store.newest(&found).await?;
    Ok(newest.map(|(name, backup)| (name.number, backup.made_at)))
}

/// Makes the database of `storage` go on after the newest backup in the store, as an admin says that it is the right one.
/// Gives the last number that a backup had.
pub(crate) async fn skip_newer(storage: &Storage) -> anyhow::Result<i64> {
    // Without the key, nobody can say which are backups of this server. It doesn't start then either.
    if let Some(vault) = SecretVault::load(storage.local_dir())?
        && let Some((number, _)) = newer(storage, Arc::new(vault)).await?
    {
        let mut tx = storage.write_tx().await?;
        set_last_number(&mut tx, number).await?;
        tx.commit().await?;
    }
    Ok(state(storage).await?.last_number)
}

/// Writes down that a backup had the number `last`.
async fn set_last_number(tx: &mut WriteTx, last: i64) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO shelter_backup_state (one, last_number) VALUES (1, ?)
         ON CONFLICT DO UPDATE SET last_number = excluded.last_number",
    )
    .bind(last)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// A time in milliseconds since the epoch, for people.
pub(crate) fn time(at: i64) -> String {
    let at = DateTime::from_timestamp_millis(at).unwrap_or_default();
    at.format("%Y-%m-%d %H:%M UTC").to_string()
}

/// Lists the backups of the database, or deletes them. The server may keep running.
#[derive(clap::Args, Debug)]
pub struct BackupsArgs {
    #[command(subcommand)]
    command: Option<BackupsCommand>,
}

#[derive(clap::Subcommand, Debug)]
enum BackupsCommand {
    /// Deletes all backups of the database, and with them what `prune` removed from projects. The server makes a new
    /// backup within a minute.
    Delete,
}

pub async fn run(storage: Arc<Storage>, args: BackupsArgs) -> anyhow::Result<()> {
    if let Some(BackupsCommand::Delete) = args.command {
        let deleted = delete_all(&storage).await?;
        println!(
            "Deleted all backups: {deleted}. A server that runs makes a new one within a minute."
        );
        return Ok(());
    }
    let (rows, state) = (rows(&storage).await?, state(&storage).await?);
    for row in rows.iter().filter(|row| row.is_complete()) {
        let result = match (row.tested_at, &row.error) {
            (Some(at), None) => format!("tested {}", time(at)),
            (Some(_), Some(error)) => format!("tested, but {error}"),
            (None, Some(error)) => format!("damaged: {error}"),
            (None, None) => "stored".to_owned(),
        };
        println!(
            "{:>6}  {}  {:>6} MiB  {result}",
            row.number,
            time(row.made_at),
            row.bytes
                .unwrap_or_default()
                .unsigned_abs()
                .div_ceil(1 << 20)
        );
    }
    if !rows.iter().any(Row::is_complete) {
        println!("There is no backup of the database.");
    }
    if state.minutes == 0 {
        println!("The server makes none: it runs with --database-backup-minutes=0, or never ran.");
    }
    match overdue(&rows, &state, now_millis()) {
        Some(why) => bail!(why),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(number: i64, made_at: i64) -> Row {
        Row {
            number,
            name: String::new(),
            made_at,
            bytes: Some(1),
            tested_at: None,
            error: None,
            is_deleted: false,
        }
    }

    #[test]
    fn a_year_of_backups_leaves_four_and_one_of_each_day() {
        let mut rows: Vec<Row> = Vec::new();
        for hour in 0..365 * 24 {
            let now = 1_800_000_000_000 + hour * HOUR;
            rows.push(row(hour + 1, now));
            if untested(&rows, now).is_some() {
                rows.last_mut().unwrap().tested_at = Some(now);
            }
            let gone: Vec<i64> = superfluous(&rows, now, HOUR)
                .iter()
                .map(|row| row.number)
                .collect();
            rows.retain(|row| !gone.contains(&row.number));
            assert!(rows.len() <= NEWEST + 7, "{rows:?}");
            // None may be from before the order to delete a project that is gone now.
            assert!(rows.iter().all(|row| now - row.made_at < DAYS * DAY));
            let tested = rows.iter().filter(|row| row.tested_at.is_some());
            assert_eq!(tested.count() as i64, (hour / 24 + 1).min(7), "{rows:?}");
        }
    }

    #[test]
    fn if_new_ones_fail_the_good_ones_stay() {
        let day = |number: i64| Row {
            tested_at: Some(number * DAY),
            ..row(number, number * DAY)
        };
        let mut rows = vec![day(1), day(2)];
        rows.extend((3..9).map(|number| Row {
            error: Some("damaged".into()),
            ..row(number, 30 * DAY + number * HOUR)
        }));
        let gone = |rows: &[Row]| -> Vec<i64> {
            let gone = superfluous(rows, 60 * DAY, HOUR).into_iter();
            gone.map(|row| row.number).collect()
        };
        assert_eq!(gone(&rows), [1, 3, 4]);
        // Without new ones on purpose, all go.
        assert_eq!(superfluous(&rows, 60 * DAY, 0).len(), rows.len());
        // One that isn't finished is nothing to delete, and doesn't count.
        rows.iter_mut().for_each(|row| row.bytes = None);
        assert_eq!(gone(&rows), [0; 0]);
    }

    #[test]
    fn a_damaged_one_is_replaced_once_and_the_clock_may_go_back() {
        let broken = |number| Row {
            error: Some("damaged".into()),
            ..row(number, 0)
        };
        assert!(is_due(&[], HOUR, 0));
        assert!(!is_due(&[row(1, 0)], HOUR, HOUR - 1) && is_due(&[row(1, 0)], HOUR, HOUR));
        assert!(is_due(&[row(1, 0), broken(2)], HOUR, MINUTE));
        assert!(!is_due(&[broken(1), broken(2)], HOUR, MINUTE));
        assert!(is_due(&[broken(1), broken(2)], HOUR, HOUR));
        assert!(untested(&[broken(1)], 0).is_none() && untested(&[row(1, 0)], 0).is_some());
        // The clock was a week ahead.
        let tested = |number, at| Row {
            tested_at: Some(at),
            ..row(number, at)
        };
        let ahead = tested(1, 7 * DAY);
        let only = std::slice::from_ref(&ahead);
        assert!(is_due(only, HOUR, 0) && untested(only, 0).is_some());
        assert!(untested(&[ahead, tested(2, 0), row(3, HOUR)], HOUR).is_none());
    }

    #[test]
    fn admins_hear_of_what_is_missing() {
        let state = State {
            minutes: 60,
            ..State::default()
        };
        let tested = |number, at| Row {
            tested_at: Some(at),
            ..row(number, at)
        };
        let is_overdue = |rows: &[Row], state: &State, now| overdue(rows, state, now).is_some();
        // Nothing yet, right after the first start.
        assert!(!is_overdue(&[], &state, DAY));
        let failing = State {
            failing_since: Some(0),
            error: Some("the bucket is gone".into()),
            ..state.clone()
        };
        assert!(!is_overdue(&[], &failing, HOUR));
        assert!(
            overdue(&[], &failing, 3 * HOUR)
                .unwrap()
                .contains("the bucket is gone")
        );
        assert!(!is_overdue(&[tested(1, 0)], &state, HOUR));
        assert!(is_overdue(&[tested(1, 0)], &state, 3 * HOUR));
        let untested = [tested(1, 0), row(2, 2 * DAY)];
        assert!(is_overdue(&untested, &state, 2 * DAY));
        assert!(!is_overdue(&untested, &state, 2 * DAY - HOUR));
        let off = State::default();
        assert!(!is_overdue(&[tested(1, 0)], &off, 9 * DAY));
    }
}
