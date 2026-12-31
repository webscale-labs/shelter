//! `shelter-server restore`: gets a server back from the newest backup of its database that works ([`backup_store`]).
//! It needs the store, and a data directory with `secrets.key`. Without `--apply`, it only tests the backup.
//!
//! With `--apply`:
//!
//! 1. The backup is unpacked beside the place of the database, and tested. All places are looked at, too: what fails here
//!    leaves the old server alone.
//! 2. The store gets a new owner. A server that still runs with the old database ends then ([`store_id`]). The command
//!    waits for that: until then, the old one runs what is due, and deletes files that the backup still lists.
//! 3. The copy gets ready to be used ([`prepare`]). Nobody can use what they signed in with before, as that may have been
//!    taken away since. Effects that waited don't run, as they may have run since. And no row may name a file that is
//!    gone: the asset service would throw the same bytes away if it got them again.
//! 4. The small files go to their places, but never over one that is there.
//! 5. The database goes to its place. Whatever ends the command before, it can run again.
//! 6. The data of apps comes back from their own backups.
//!
//! What is newer than the backup is lost: `shelter_restored` says since when, and `shelter_restores` tells it to clients.
//! They keep what they have, and push it again. For a day, the server deletes nothing that was in the store then
//! ([`TakeOver::is_recent`]), so that another backup can still be tried. And it deploys, merges and deletes nothing by
//! itself until an admin has looked ([`is_held`]).
//!
//! [`backup_store`]: crate::server::backup_store

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail, ensure};
use sea_orm::{
    ActiveModelTrait as _, ConnectionTrait, DbErr, EntityTrait as _, IntoActiveModel as _, Set,
};
use treat::assets::sqlx;
use treat::assets::sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqlitePool};
use treat::assets::sqlx::{ConnectOptions as _, Connection as _};

use crate::server::app_backups::{self, Backups, Broken};
#[cfg(test)]
use crate::server::app_data::Steps;
use crate::server::app_data::{Free, free_space};
use crate::server::backup_store::{Backup, BackupStore, FILE, Name};
use crate::server::ci_cache::blocking;
use crate::server::database_backups::{check_room, list, look_through, remove_dirs, time};
use crate::server::db::{self, write_txn};
use crate::server::entities::project_app_data;
use crate::server::project_data::ProjectFiles;
use crate::server::query::{column, exists, scalar, statement};
use crate::server::secrets::{KEY_FILE, SecretVault};
use crate::server::sites;
use crate::server::storage::{self, Blobs, GOES_BACK, Storage, now_millis};
use crate::server::store_id::{self, TakeOver};
use crate::server::stored_files::{Asset, StoredFiles};
use crate::server::{ci_effects, ci_runners, ci_schedules, data_lock, tokens};

const MINUTE: i64 = 60 * 1000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
/// How long an old server may still run once the store isn't its own. It looks every minute.
const OLD_SERVER_ENDS: Duration = Duration::from_secs(75);

/// How the directory starts that a backup is unpacked into.
const UNPACKED: &str = ".restore-";
/// The files of a database. The last two are only there while it is in use, or after a crash.
const DATABASE: [&str; 3] = [FILE, "shelter.db-wal", "shelter.db-shm"];
/// The directories whose files are named by the number of an operation, a job or a result. Others get these numbers after
/// a restore. None of them has anything that outlasts a few days.
const BY_NUMBER: [&str; 4] = ["jj", "debug-snapshots", "repro-nars", "runner-uploads"];

/// Gets the server back from the newest backup of its database that works.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct RestoreArgs {
    /// Does it. Without this, the command only tests the backup, and says what would come back.
    #[arg(long)]
    pub(crate) apply: bool,
    /// Takes the backup with this number, also if it is older than a day, or if projects lack files.
    #[arg(long)]
    pub(crate) number: Option<i64>,
}

pub async fn run(database: &Path, blobs: &Blobs, args: &RestoreArgs) -> anyhow::Result<()> {
    let restore = Restore {
        data_dir: storage::data_dir(database),
        blobs,
        args,
        now: now_millis(),
        old_server_ends: OLD_SERVER_ENDS,
        free: Arc::new(free_space),
        say: &|line| println!("{line}"),
        #[cfg(test)]
        steps: None,
    };
    restore.run().await
}

/// Deletes what a command left that was killed after the database was in its place. Before that, the next one does it.
pub(crate) async fn remove_unfinished(data_dir: &Path) -> anyhow::Result<()> {
    remove_dirs(data_dir, UNPACKED).await
}

/// The backup that the database of this server is from, if it is from one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Restored {
    pub number: i64,
    /// When the database was as in the backup, in milliseconds since the epoch.
    pub made_at: i64,
    pub restored_at: i64,
}

/// The last restore of the database.
pub(crate) async fn last(pool: &SqlitePool) -> sqlx::Result<Option<Restored>> {
    let last: Option<(i64, i64, i64)> =
        sqlx::query_as("SELECT number, made_at, restored_at FROM shelter_restored")
            .fetch_optional(pool)
            .await?;
    Ok(last.map(|(number, made_at, restored_at)| Restored {
        number,
        made_at,
        restored_at,
    }))
}

/// The projects that someone wanted to be deleted when the backup was made. They may have called it off since.
const DELETIONS: &str =
    "SELECT path FROM shelter_deletions JOIN shelter_projects USING (project_id) ORDER BY path";

/// Whether the database is from a backup, and no admin has looked at the server since. Until then, it deploys, merges and
/// deletes nothing by itself: in the time that is lost, someone may have called that off, or it is done already, and maybe
/// something newer after it.
pub(crate) async fn is_held(db: &impl ConnectionTrait) -> Result<bool, DbErr> {
    exists(db, "SELECT 1 FROM shelter_restored WHERE held = 1", []).await
}

/// What waits until an admin has looked.
pub(crate) struct Held {
    /// The restore in `shelter_restores`.
    pub restore: String,
    /// The projects that are deleted then.
    pub deletions: Vec<String>,
}

pub(crate) async fn held(pool: &SqlitePool) -> sqlx::Result<Option<Held>> {
    let restore = "SELECT restore FROM shelter_restored WHERE held = 1";
    let Some(restore) = sqlx::query_scalar(restore).fetch_optional(pool).await? else {
        return Ok(None);
    };
    let deletions = sqlx::query_scalar(DELETIONS).fetch_all(pool).await?;
    Ok(Some(Held { restore, deletions }))
}

/// Notes that an admin has looked at the server after `restore`.
pub(crate) async fn release(storage: &Storage, restore: &str) -> anyhow::Result<()> {
    let mut tx = storage.write_tx().await?;
    sqlx::query("UPDATE shelter_restored SET held = 0 WHERE restore = ?")
        .bind(restore)
        .execute(&mut *tx)
        .await?;
    Ok(tx.commit().await?)
}

/// One run of the command.
pub(crate) struct Restore<'a> {
    pub data_dir: PathBuf,
    pub blobs: &'a Blobs,
    pub args: &'a RestoreArgs,
    /// The time, in milliseconds since the epoch.
    pub now: i64,
    /// How long to wait for an old server that still runs.
    pub old_server_ends: Duration,
    pub free: Free,
    /// Gets each line for the operator.
    pub say: &'a (dyn Fn(String) + Sync),
    /// Sees each step.
    #[cfg(test)]
    pub steps: Option<Steps>,
}

/// A backup that could be read, and is unpacked.
struct Tested {
    name: Name,
    backup: Backup,
    /// The projects of which files are gone from the store.
    lacking: BTreeSet<String>,
}

/// What people have to do again after a restore.
#[derive(Default)]
struct Changed {
    tokens: u64,
    runners: u64,
    /// The projects with effects that waited or were due.
    effects: BTreeSet<String>,
    /// The projects whose site is offline, as its files are gone.
    sites: BTreeSet<String>,
    /// The projects that are deleted once an admin has looked.
    deletions: BTreeSet<String>,
    /// The projects whose apps keep the disk that they have here.
    disks: BTreeSet<String>,
}

impl Restore<'_> {
    pub async fn run(&self) -> anyhow::Result<()> {
        let begun = Instant::now();
        let files = StoredFiles::new(self.blobs)?;
        let mut found = BackupStore::find(&files).await?.complete;
        ensure!(
            !found.is_empty(),
            "There is no backup of a database in {}. Check --data and the --s3 options.",
            files.location()
        );
        let vault = Arc::new(self.vault(&files, &found).await?);
        let id = store_id::of_store(&files).await?;
        let id = id.with_context(|| format!("The store ID is gone from {}.", files.location()))?;
        let _lock = match self.args.apply {
            true => {
                let lock = data_lock::take(&self.data_dir)?;
                self.check_place(&id).await?;
                remove_unfinished(&self.data_dir).await?;
                lock
            }
            false => None,
        };

        let store = BackupStore::new(files.clone(), vault.clone(), id.clone());
        let all = found.clone();
        if let Some(number) = self.args.number {
            found.retain(|name| name.number == number);
            if found.is_empty() {
                let all = describe_all(&store, &all).await;
                bail!("There is no backup with the number {number}. There are: {all}.");
            }
        }
        let (dir, tested) = self.choose(&store, &id, found).await?;
        let age = self.now - tested.backup.made_at;
        (self.say)(format!(
            "Backup {} of {}, {}, works. {}.",
            tested.name.number,
            time(tested.backup.made_at),
            describe_age(age),
            count(&dir.path().join(FILE)).await?
        ));
        if !tested.lacking.is_empty() {
            (self.say)(format!(
                "Files of these projects are gone from the store: {}. They come back, but don't work.",
                list(&tested.lacking)
            ));
        }
        let is_old = age >= DAY && self.args.number.is_none();
        let wants_number = format!(
            "This backup is older than a day. If it is the right one, name it: --number {}",
            tested.name.number
        );
        if !self.args.apply {
            if is_old {
                (self.say)(wants_number);
            }
            let all = describe_all(&store, &all).await;
            (self.say)(format!("All backups, by their numbers: {all}."));
            (self.say)("Nothing was changed. Run this again with --apply to restore it.".into());
            return Ok(());
        }
        ensure!(!is_old, wants_number);
        self.step("tested").await;

        let small = small_files(dir.path().to_owned()).await?;
        self.make_places(&small).await?;
        let owner = store_id::random()?;
        store_id::write_owner(&files, &owner).await?;
        self.step("owned").await;
        (self.say)(format!(
            "The store is that of this server now. If an old one still runs, it ends within {} seconds. Waiting for that.",
            self.old_server_ends.as_secs()
        ));
        tokio::time::sleep(self.old_server_ends).await;
        // Until here, it could make more.
        let newest = BackupStore::find(&files).await?.complete;
        let newest = store.newest(&newest).await?;
        let last_number = newest.map_or(0, |(name, _)| name.number);
        let restored = Restored {
            number: tested.name.number,
            made_at: tested.backup.made_at,
            restored_at: self.now,
        };
        let taken = TakeOver {
            at: self.now,
            last_number,
        };
        let database = dir.path().join(FILE);
        let storage = Storage::open(&database, self.blobs.clone(), false).await?;
        store_id::set_owner(storage.pool(), &owner).await?;
        taken.write(storage.pool()).await?;
        let now = self.now + i64::try_from(begun.elapsed().as_millis())?;
        let (data_dir, backup) = (&self.data_dir, &tested.backup);
        let changed = prepare(&storage, data_dir, &restored, now, last_number, backup).await?;
        close(storage).await?;
        self.step("prepared").await;
        self.place(dir, small, &id).await?;
        self.step("placed").await;
        self.explain(&restored, &changed);
        self.restore_apps(vault).await
    }

    /// Tells a test that the command got so far. It could end here.
    #[allow(clippy::unused_async, reason = "only tests wait")]
    async fn step(&self, _name: &'static str) {
        #[cfg(test)]
        if let Some(steps) = &self.steps {
            steps(_name).await;
        }
    }

    /// The key in the data directory, if any of the backups `found` needs it. Someone else can have put others there.
    async fn vault(&self, files: &StoredFiles, found: &[Name]) -> anyhow::Result<SecretVault> {
        let vault = SecretVault::load(&self.data_dir)?;
        let fingerprint = vault.as_ref().map(SecretVault::fingerprint);
        let mut needed = None;
        for name in found.iter().rev() {
            let key = BackupStore::needed_key(files, name).await?;
            if key.is_some() && key == fingerprint {
                needed = None;
                break;
            }
            needed = needed.or(key);
        }
        let path = self.data_dir.join(KEY_FILE);
        let path = path.display();
        let which = needed.as_ref().map_or_else(String::new, |needed| {
            format!(" It is the one whose SHA-256 begins with {needed}.")
        });
        let vault = vault.with_context(|| {
            format!("{path} is missing. Without it, nobody can read the backups. Put your copy of it there.{which}")
        })?;
        ensure!(
            needed.is_none(),
            "{path} is not the key of the backups.{which}"
        );
        Ok(vault)
    }

    /// Checks that the data directory has no database, and no files of another store than that with the ID `id`.
    async fn check_place(&self, id: &str) -> anyhow::Result<()> {
        for file in DATABASE {
            let path = self.data_dir.join(file);
            ensure!(
                !path.try_exists()?,
                "{} is there. Move {} elsewhere first: a restore takes their place.",
                path.display(),
                DATABASE.join(", ")
            );
        }
        let of_dir = store_id::of_store(&StoredFiles::Directory(self.data_dir.clone())).await?;
        ensure!(
            of_dir.is_none_or(|of_dir| of_dir == id),
            "The files in {} belong to another server than the store. Use an empty data directory.",
            self.data_dir.display()
        );
        Ok(())
    }

    /// The first of `names`, from the last to the first, that works, unpacked into the directory. If all projects
    /// lack files in each, only a number that someone named gets one.
    async fn choose(
        &self,
        store: &BackupStore,
        id: &str,
        names: Vec<Name>,
    ) -> anyhow::Result<(tempfile::TempDir, Tested)> {
        let mut best = None;
        for name in names.into_iter().rev() {
            let number = name.number;
            let data_dir = self.data_dir.clone();
            let dir = blocking(move || {
                Ok(tempfile::Builder::new()
                    .prefix(UNPACKED)
                    .tempdir_in(data_dir)?)
            })
            .await?;
            match self.test(store, id, name, dir.path()).await {
                Ok(tested) if tested.lacking.is_empty() || self.args.number.is_some() => {
                    return Ok((dir, tested));
                }
                Ok(tested) => {
                    (self.say)(format!(
                        "Backup {number} of {} is skipped: files that it needs are gone, of {}.",
                        time(tested.backup.made_at),
                        list(&tested.lacking)
                    ));
                    best = best.or(Some((number, tested.lacking)));
                }
                Err(error) if error.is::<Broken>() => {
                    (self.say)(format!("Backup {number} is skipped: {error:#}."));
                }
                Err(error) => return Err(error),
            }
        }
        match best {
            Some((number, lacking)) => bail!(
                "No backup has all files of its projects. With --number {number}, all comes back but {}.",
                list(&lacking)
            ),
            None => bail!("No backup works."),
        }
    }

    /// Reads the backup `name` into the empty directory `to`. The error is [`Broken`] if it can't be used.
    async fn test(
        &self,
        store: &BackupStore,
        id: &str,
        name: Name,
        to: &Path,
    ) -> anyhow::Result<Tested> {
        let backup = store.index(&name).await?;
        check_room(&self.free, &self.data_dir, None, backup.unpacked).await?;
        store.unpack(&name, &backup, to.to_owned()).await?;
        let needed = look_through(&to.join(FILE), id, self.now).await;
        let lacking = store.files().lacking(needed.context(Broken)?).await?;
        Ok(Tested {
            name,
            backup,
            lacking: lacking.into_iter().map(|asset| asset.project).collect(),
        })
    }

    /// Makes the directories of the files `small`, and checks that they and those that lose their files can be written.
    async fn make_places(&self, small: &[PathBuf]) -> anyhow::Result<()> {
        use std::os::unix::fs::DirBuilderExt as _;

        let of_files = small.iter().filter_map(|file| file.parent());
        let of_files = of_files.map(|dir| self.data_dir.join(dir));
        let by_number = BY_NUMBER.iter().map(|name| self.data_dir.join(name));
        let dirs: BTreeSet<PathBuf> = of_files
            .chain(by_number.filter(|dir| dir.exists()))
            .collect();
        blocking(move || {
            for dir in dirs {
                let mut new = std::fs::DirBuilder::new();
                let made = new.recursive(true).mode(0o700).create(&dir);
                made.and_then(|()| tempfile::tempfile_in(&dir))
                    .with_context(|| format!("write into {}", dir.display()))?;
            }
            Ok(())
        })
        .await
    }

    /// Puts the files `small` and the database from `dir` into the data directory of the store `id`.
    async fn place(
        &self,
        dir: tempfile::TempDir,
        small: Vec<PathBuf>,
        id: &str,
    ) -> anyhow::Result<()> {
        let data_dir = self.data_dir.clone();
        blocking(move || {
            for name in BY_NUMBER {
                empty(&data_dir.join(name)).with_context(|| format!("empty {name}"))?;
            }
            Ok(())
        })
        .await?;
        for file in place_files(dir.path(), small, &self.data_dir).await? {
            (self.say)(format!(
                "{} stays as it is. That of the backup is another one.",
                self.data_dir.join(file).display()
            ));
        }
        store_id::mark_data_dir(&self.data_dir, id).await?;
        self.step("filled").await;
        let database = tempfile::TempPath::try_from_path(dir.path().join(FILE))?;
        let to = self.data_dir.clone();
        blocking(move || {
            std::fs::File::open(&database)?.sync_all()?;
            // Unlike a rename, it fails if there is one.
            database.persist_noclobber(to.join(FILE))?;
            std::fs::File::open(to)?.sync_all()?;
            Ok(dir.close()?)
        })
        .await
        .context("put the database into its place")
    }

    fn explain(&self, restored: &Restored, changed: &Changed) {
        let say = |line: String| (self.say)(line);
        say(format!(
            "Restored. What people changed after {} is lost. Look at bans, roles, invitations, secrets and at who can \
             see which project first.",
            time(restored.made_at)
        ));
        let then = match changed.deletions.is_empty() {
            true => String::new(),
            false => format!(
                " Then these projects are deleted, unless you cancel that in their settings: {}.",
                list(&changed.deletions)
            ),
        };
        say(format!(
            "* The server deploys, merges and deletes nothing by itself until a server admin confirms in Settings → \
             Backups that they looked.{then}"
        ));
        say("* Everybody has to sign in again.".into());
        if changed.tokens > 0 {
            say(format!(
                "* Access tokens are paused: {}. Their users confirm them in their settings, or you with \
                 `shelter-server token confirm`.",
                changed.tokens
            ));
        }
        if changed.runners > 0 {
            say(format!(
                "* CI runners are paused: {}. Those who manage them resume them in the settings, or you with \
                 `shelter-server runner enable`.",
                changed.runners
            ));
        }
        if !changed.effects.is_empty() {
            say(format!(
                "* Effects don't run that waited or were due, as they may have run since: look at {}.",
                list(&changed.effects)
            ));
        }
        if !changed.sites.is_empty() {
            say(format!(
                "* The sites of these projects are offline until their next build: {}.",
                list(&changed.sites)
            ));
        }
        if !changed.disks.is_empty() {
            say(format!(
                "* Apps whose data is still here keep it. It may be newer than the app, so the server backs it up before \
                 the app starts: {}.",
                list(&changed.disks)
            ));
        }
    }

    /// Gets the data of the apps back.
    async fn restore_apps(&self, vault: Arc<SecretVault>) -> anyhow::Result<()> {
        let database = self.data_dir.join(FILE);
        let storage = Arc::new(Storage::open(&database, self.blobs.clone(), false).await?);
        let db = db::for_command(&storage).await?;
        let has_data = "SELECT 1 FROM project_app_data";
        let mut lost = 0;
        if exists(&db, has_data, []).await? {
            let backups = Backups::new(db, self.data_dir.clone(), storage.clone(), vault);
            let restored = backups.restore_missing().await.context(
                "All is restored but the data of apps. Get that with `shelter-server app-data restore --missing` before \
                 you start the server",
            )?;
            for restored in restored {
                lost += usize::from(restored.from.is_none());
                app_backups::describe(&restored)
                    .into_iter()
                    .for_each(self.say);
            }
        }
        storage.pool().close().await;
        (self.say)("Start the server now, with the options that it had.".into());
        ensure!(
            lost == 0,
            "All is restored but the data of some apps: {lost}. They don't start without it."
        );
        Ok(())
    }
}

/// Makes the database of `storage`, a copy from `backup`, ready for a server in `data_dir`. The next backup gets a
/// number above `last_number`. An old server may have run what was due until `now`.
async fn prepare(
    storage: &Storage,
    data_dir: &Path,
    restored: &Restored,
    now: i64,
    last_number: i64,
    backup: &Backup,
) -> anyhow::Result<Changed> {
    let db = db::for_command(storage).await?;
    let all: Vec<(String, String, String, Option<i64>)> =
        sqlx::query_as("SELECT namespace, digest, upload, size FROM treat_assets")
            .fetch_all(storage.pool())
            .await?;
    let all = all
        .into_iter()
        .map(|(namespace, digest, upload, size)| Asset {
            project: String::new(),
            namespace,
            digest,
            upload: Some(upload),
            size: size.and_then(|size| u64::try_from(size).ok()),
        });
    let lost = storage.files().lacking(all.collect()).await?;
    let txn = write_txn(&db).await?;
    let sites = forget(&txn, &lost).await?;
    let waiting = "SELECT DISTINCT p.path FROM projects p WHERE EXISTS (
                       SELECT 1 FROM sandbox_jobs j
                       WHERE j.project_id = p.id AND j.kind = 'effect' AND j.status IN ('queued', 'running'))
                   OR EXISTS (
                       SELECT 1 FROM ci_schedules s
                       WHERE s.project_id = p.id AND s.kind = 'hercules_effect' AND s.enabled = 1
                         AND s.next_run_at <= ?)";
    let effects = column(&txn, waiting, [now.into()]).await?;
    ci_effects::end_restored(&txn).await?;
    ci_schedules::skip_restored(&txn, now).await?;
    let changed = Changed {
        tokens: tokens::end_sign_ins(&txn).await?,
        runners: ci_runners::pause_restored(&txn).await?,
        effects,
        sites,
        deletions: column(&txn, DELETIONS, []).await?,
        disks: keep_disks(&txn, data_dir).await?,
    };
    for sql in [
        // Their files stay on the old machine.
        "DELETE FROM ci_debug_snapshots",
        "UPDATE shelter_backup_state SET failing_since = NULL, error = NULL",
    ] {
        txn.execute_unprepared(sql).await?;
    }
    let id = store_id::random()?;
    // The copy was made before its backup was complete.
    let complete = "UPDATE shelter_database_backups SET bytes = ? WHERE number = ?";
    let bytes = i64::try_from(backup.bytes)?;
    txn.execute_raw(statement(complete, [bytes.into(), restored.number.into()]))
        .await?;
    let last = "UPDATE shelter_backup_state SET last_number = max(last_number, ?)";
    txn.execute_raw(statement(last, [last_number.into()]))
        .await?;
    let held = "INSERT INTO shelter_restored (one, number, made_at, restored_at, restore) VALUES (1, ?, ?, ?, ?)
                ON CONFLICT DO UPDATE SET number = excluded.number, made_at = excluded.made_at,
                    restored_at = excluded.restored_at, restore = excluded.restore, held = 1";
    let from = [
        restored.number.into(),
        restored.made_at.into(),
        restored.restored_at.into(),
        id.as_str().into(),
    ];
    txn.execute_raw(statement(held, from)).await?;
    txn.execute_raw(statement(GOES_BACK, [id.into()])).await?;
    txn.commit().await?;
    Ok(changed)
}

/// Forgets which version of an app had its disk last, if that is still in `data_dir`: it may be one that the database
/// `txn` doesn't have, and it may have changed the data. So no version gets the disk without a backup of it
/// ([`Disks::prepare`](crate::server::app_data::Disks::prepare)). Gives the projects.
async fn keep_disks(
    txn: &impl ConnectionTrait,
    data_dir: &Path,
) -> anyhow::Result<BTreeSet<String>> {
    let mut kept = BTreeSet::new();
    for data in project_app_data::Entity::find().all(txn).await? {
        let dir = ProjectFiles::AppData.dir(data_dir, &data.project_id);
        if !dir.join(&data.disk).try_exists()? {
            continue;
        }
        let path = "SELECT path FROM projects WHERE id = ?";
        let path: Option<String> = scalar(txn, path, [data.project_id.as_str().into()]).await?;
        kept.extend(path);
        let mut data = data.into_active_model();
        data.last_deployment = Set(None);
        data.last_commit = Set(None);
        data.has_started = Set(false);
        data.update(txn).await?;
    }
    Ok(kept)
}

/// Removes what the database `txn` says of the files `lost`, which the store lacks. What names one can be made again, or
/// is broken without it: a project whose pack is gone keeps the name of the pack, so that whoever still has it can
/// upload it. Gives the projects whose site goes offline.
async fn forget(txn: &impl ConnectionTrait, lost: &[Asset]) -> anyhow::Result<BTreeSet<String>> {
    txn.execute_unprepared(
        "CREATE TEMP TABLE lost (project_id BLOB, row_id TEXT, namespace TEXT, digest TEXT,
                                 PRIMARY KEY (namespace, digest))",
    )
    .await?;
    for asset in lost {
        let project = storage::ProjectId::from_bytes(&hex::decode(&asset.namespace)?);
        let project = project.context("a stored file is of no project")?;
        let add = "INSERT INTO lost VALUES (?, ?, ?, ?)";
        let values = [
            project.as_bytes().to_vec().into(),
            project.row_id().into(),
            asset.namespace.as_str().into(),
            asset.digest.as_str().into(),
        ];
        txn.execute_raw(statement(add, values)).await?;
    }
    let offline = "SELECT p.path FROM site_environments e
                   JOIN site_deployments d ON d.id = e.active_id
                   JOIN projects p ON p.id = e.project_id
                   WHERE (e.project_id, d.nar_id) IN (SELECT row_id, digest FROM lost)";
    let offline = column(txn, offline, []).await?;
    let pending = "UPDATE site_deployments AS d SET nar_id = NULL, reason = ?
                   WHERE state = 'pending' AND EXISTS (
                       SELECT 1 FROM site_environments e JOIN lost l ON l.row_id = e.project_id
                       WHERE e.id = d.environment_id AND l.digest = d.nar_id)";
    txn.execute_raw(statement(pending, [sites::LOST.into()]))
        .await?;
    for sql in [
        "DELETE FROM shelter_clones WHERE (project_id, clone_id) IN (SELECT project_id, digest FROM lost)",
        "DELETE FROM shelter_kept_packs WHERE (project_id, pack_id) IN (SELECT project_id, digest FROM lost)",
        "DELETE FROM shelter_hidden_refs WHERE (project_id, name) IN (
             SELECT h.project_id, h.name FROM shelter_hidden_packs h
             JOIN lost l ON l.project_id = h.project_id AND l.digest = h.pack_id)",
        "DELETE FROM shelter_packs WHERE (published = 0 OR retired_at IS NOT NULL)
             AND (project_id, pack_id) IN (SELECT project_id, digest FROM lost)",
        "DELETE FROM shelter_archives WHERE (project_id, archive_id) IN (SELECT project_id, digest FROM lost)",
        // The next build looks which closures are still whole.
        "DELETE FROM shelter_exports WHERE project_id IN (
             SELECT n.project_id FROM shelter_nars n
             JOIN lost l ON l.project_id = n.project_id AND l.digest = n.nar_id)",
        "DELETE FROM shelter_nar_derivers WHERE (project_id, path_hash) IN (
             SELECT n.project_id, n.path_hash FROM shelter_nars n
             JOIN lost l ON l.project_id = n.project_id AND l.digest = n.nar_id)",
        "DELETE FROM shelter_nars WHERE (project_id, nar_id) IN (SELECT project_id, digest FROM lost)",
        "DELETE FROM shelter_builds AS b WHERE NOT EXISTS (
             SELECT 1 FROM shelter_nars n WHERE n.project_id = b.project_id
             AND n.path_hash = substr(b.store_path, 12, 32))",
        "DELETE FROM shelter_site_nars WHERE (project_id, nar_id) IN (SELECT project_id, digest FROM lost)",
        "DELETE FROM site_deployments AS d WHERE EXISTS (
             SELECT 1 FROM site_environments e JOIN lost l ON l.row_id = e.project_id
             WHERE e.id = d.environment_id AND l.digest = d.nar_id)",
        "DELETE FROM project_app_backups WHERE (project_id, asset_id) IN (SELECT row_id, digest FROM lost)",
        "DELETE FROM shelter_app_backups WHERE (project_id, asset_id) IN (SELECT project_id, digest FROM lost)",
        "DELETE FROM treat_asset_references WHERE (namespace, digest) IN (SELECT namespace, digest FROM lost)",
        "DELETE FROM treat_assets WHERE (namespace, digest) IN (SELECT namespace, digest FROM lost)",
        "DROP TABLE lost",
    ] {
        txn.execute_unprepared(sql).await?;
    }
    Ok(offline)
}

/// Closes the database of `storage`, so that all of it is in its one file.
async fn close(storage: Storage) -> anyhow::Result<()> {
    let checkpoint = "PRAGMA wal_checkpoint(TRUNCATE)";
    let (is_busy, _, _): (i64, i64, i64) =
        sqlx::query_as(checkpoint).fetch_one(storage.pool()).await?;
    ensure!(is_busy == 0, "the copy of the database is in use");
    storage.pool().close().await;
    Ok(())
}

/// The files of a backup in `dir` besides the database, by their names below it.
async fn small_files(dir: PathBuf) -> anyhow::Result<Vec<PathBuf>> {
    blocking(move || {
        let (mut waiting, mut found) = (vec![dir.clone()], Vec::new());
        while let Some(path) = waiting.pop() {
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                match entry.file_type()?.is_dir() {
                    true => waiting.push(entry.path()),
                    false => found.push(entry.path().strip_prefix(&dir)?.to_owned()),
                }
            }
        }
        found.retain(|file| file != Path::new(FILE));
        Ok(found)
    })
    .await
}

/// Moves `files` from the directory `from` to `to`, where their directories are. Gives those that are there already with
/// another content, which stay.
async fn place_files(from: &Path, files: Vec<PathBuf>, to: &Path) -> anyhow::Result<Vec<PathBuf>> {
    use tokio::fs::{File, read, try_exists};

    let mut kept = Vec::new();
    for file in files {
        let (source, target) = (from.join(&file), to.join(&file));
        if try_exists(&target).await? {
            if read(&source).await? != read(&target).await? {
                kept.push(file);
            }
            continue;
        }
        File::open(&source).await?.sync_all().await?;
        let moved = ci_effects::move_file(&source, &target).await;
        moved.with_context(|| format!("write {}", target.display()))?;
        let dirs = target.ancestors().skip(1);
        for dir in dirs.take_while(|dir| dir.starts_with(to)) {
            File::open(dir).await?.sync_all().await?;
        }
    }
    Ok(kept)
}

/// Deletes what is in the directory `dir`, if there is one. It stays itself, as it can be a link or a file system.
fn empty(dir: &Path) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        match entry.file_type()?.is_dir() {
            true => std::fs::remove_dir_all(entry.path())?,
            false => std::fs::remove_file(entry.path())?,
        }
    }
    Ok(())
}

/// The backups `names`, the newest first, for people.
async fn describe_all(store: &BackupStore, names: &[Name]) -> String {
    let mut all = Vec::new();
    for name in names.iter().rev() {
        let number = name.number;
        all.push(match store.index(name).await {
            Ok(backup) => format!("{number} of {}", time(backup.made_at)),
            Err(_) => format!("{number}, which can't be read"),
        });
    }
    all.join(", ")
}

/// How much the database `file` has, for people.
async fn count(file: &Path) -> anyhow::Result<String> {
    let options = SqliteConnectOptions::new()
        .filename(file)
        .read_only(true)
        .immutable(true)
        .disable_statement_logging();
    let mut copy = SqliteConnection::connect_with(&options).await?;
    let (projects, users, apps): (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM shelter_projects), (SELECT count(*) FROM users),
                (SELECT count(*) FROM project_app_data)",
    )
    .fetch_one(&mut copy)
    .await?;
    copy.close().await?;
    Ok(format!(
        "Projects: {projects}, accounts: {users}, apps with data: {apps}"
    ))
}

fn describe_age(age: i64) -> String {
    match age {
        ..MINUTE => "just made".into(),
        MINUTE..HOUR => format!("{} minutes old", age / MINUTE),
        HOUR..DAY => format!("{} hours old", age / HOUR),
        _ => format!("{} days old", age / DAY),
    }
}
