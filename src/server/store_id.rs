//! The store ID: a random name that a database shares with the files it describes.
//!
//! The serving process deletes the files that its database doesn't list, so the files of another
//! database would all go: with a mistyped `--data`, another bucket, or a `shelter.db` that is gone and
//! was created again. So the database, the asset store (the directory `assets/` or the bucket), and the
//! data directory, for the files of [`project_data`](crate::server::project_data), all keep the same ID,
//! and a server that finds another one, or none beside files, doesn't start. The directory with the data of apps
//! has the ID once more, as it can have a file system of its own ([`is_marked`]). `shelter-server
//! adopt-store` is the way out: it gives them the ID of the database.
//!
//! Copies of one database have the same ID, such as that of a server that is thought to be gone and the one that
//! [`restore`](crate::server::restore) made from a backup. Only one of them may delete files. So the store and the
//! database also share the *owner*, a random value that each restore and each `adopt-store` makes anew. A server that
//! finds another one in the store ends ([`TakenOver`]). For a day after that, nothing goes that was there
//! ([`TakeOver`]).

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use treat::assets::sqlx::{self, SqlitePool};

use crate::server::project_data::{self, ProjectFiles};
use crate::server::storage::Blobs;
use crate::server::stored_files::StoredFiles;

/// The file with the ID.
const NAME: &str = "store-id";
/// The file with the owner, only in the store.
const OWNER: &str = "store-owner";

/// The error that the store belongs to another server now. This one has the files in this place.
#[derive(Debug)]
pub(crate) struct TakenOver(String);

impl std::fmt::Display for TakenOver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Another server took over the files in {}: someone restored a backup of this database, or ran \
             `shelter-server adopt-store` with a copy of it. Two servers would delete each other's files, so this one \
             doesn't run. If it is the right one, run `shelter-server adopt-store` with its options, and start it again \
             (docs/operations.md, \"After a loss\").",
            self.0
        )
    }
}

impl std::error::Error for TakenOver {}

/// When a database took the store over from another copy of itself, and what was there. All 0 if it never did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TakeOver {
    /// In milliseconds since the epoch.
    pub at: i64,
    /// The highest number of a backup of the database.
    pub last_number: i64,
}

impl TakeOver {
    /// Whether someone may still find that another copy is the right one, so that nothing may go that was there.
    pub fn is_recent(&self, now: i64) -> bool {
        const DAY: i64 = 24 * 60 * 60 * 1000;

        now - self.at < DAY
    }

    /// That of the database of `pool`.
    pub async fn read(pool: &SqlitePool) -> sqlx::Result<Self> {
        let taken = "SELECT taken_at, last_number FROM shelter_store_owner";
        let taken: Option<(i64, i64)> = sqlx::query_as(taken).fetch_optional(pool).await?;
        let (at, last_number) = taken.unwrap_or_default();
        Ok(Self { at, last_number })
    }

    /// Writes down that the database of `pool`, which has an owner, took the store over.
    pub async fn write(&self, pool: &SqlitePool) -> sqlx::Result<()> {
        sqlx::query("UPDATE shelter_store_owner SET taken_at = ?, last_number = ?")
            .bind(self.at)
            .bind(self.last_number)
            .execute(pool)
            .await?;
        Ok(())
    }
}

/// A place with files that the database describes.
struct Place {
    /// Where the ID is.
    at: StoredFiles,
    /// The directories with the files, unless they are in a bucket.
    files: Vec<PathBuf>,
}

/// The places whose files a database describes.
pub(crate) struct Places {
    database: PathBuf,
    data_dir: PathBuf,
    assets: Place,
    project_files: Place,
}

impl Places {
    /// Those of the `database` in `data_dir` with `blobs`.
    pub fn new(database: &Path, data_dir: &Path, blobs: &Blobs) -> anyhow::Result<Self> {
        Ok(Self {
            database: database.to_owned(),
            assets: Place {
                files: match blobs {
                    Blobs::Directory(root) => vec![root.clone()],
                    Blobs::S3 { .. } => Vec::new(),
                },
                at: StoredFiles::new(blobs)?,
            },
            data_dir: data_dir.to_owned(),
            project_files: Place {
                at: StoredFiles::Directory(data_dir.to_owned()),
                files: project_data::roots(data_dir).collect(),
            },
        })
    }

    /// Refuses to create the database beside the files of another one.
    pub async fn check_new(&self) -> anyhow::Result<()> {
        self.unbound(None, false).await.map(drop)
    }

    /// Checks that the files belong to the open database, and gives places without files, as in a new
    /// installation, its ID.
    pub async fn bind(&self, pool: &SqlitePool) -> anyhow::Result<()> {
        let id = stored(pool).await?;
        let listed = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM shelter_packs) \
                 OR EXISTS (SELECT 1 FROM shelter_archives) OR EXISTS (SELECT 1 FROM shelter_nars)",
        );
        let listed = listed.fetch_one(pool).await?;
        let unbound = self.unbound(id.as_deref(), listed).await?;
        if !unbound.is_empty() {
            // The database first: after a stop in between, the places are still empty.
            let id = load_or_create(pool).await?;
            for place in unbound {
                place.write(&id).await?;
            }
        }
        let own = owner(pool).await?;
        match (read(&self.assets.at, OWNER).await?, own) {
            (Some(found), Some(own)) if found == own => Ok(()),
            (Some(_), _) => bail!(TakenOver(self.assets.at.location())),
            // The first start with a version that has owners.
            (None, own) => {
                let own = match own {
                    Some(own) => own,
                    None => random()?,
                };
                set_owner(pool, &own).await?;
                write_owner(&self.assets.at, &own).await
            }
        }
    }

    /// Fails with [`TakenOver`] if the store belongs to another server now, and with another error if it isn't there, is
    /// that of another database, or doesn't say whose it is. A disk that isn't mounted, and the store of a command that
    /// lacks the options of the bucket, look like one from which all is gone.
    pub async fn check_owner(&self, pool: &SqlitePool) -> anyhow::Result<()> {
        let files = &self.assets.at;
        if !self.has_assets(pool).await? {
            bail!(
                "{} is not the store of this database. Is it mounted, and are --data and the --s3 options those of the \
                 server?",
                files.location()
            );
        }
        match read(files, OWNER).await? {
            Some(found) if owner(pool).await?.is_some_and(|own| own == found) => Ok(()),
            Some(_) => bail!(TakenOver(files.location())),
            None => bail!("the file {OWNER} is gone from {}", files.location()),
        }
    }

    /// Makes the files those of the open database, whosever they were. It took them over as `taken` says.
    pub async fn adopt(&self, pool: &SqlitePool, taken: &TakeOver) -> anyhow::Result<()> {
        let id = load_or_create(pool).await?;
        for place in [&self.assets, &self.project_files] {
            place.write(&id).await?;
        }
        let apps = ProjectFiles::AppData.root(&self.data_dir);
        if tokio::fs::try_exists(apps.join(NAME)).await? {
            Place::directory(apps).write(&id).await?;
        }
        let own = random()?;
        set_owner(pool, &own).await?;
        // Before the store has the owner: whatever fails then, nothing is deleted for a day.
        taken.write(pool).await?;
        write_owner(&self.assets.at, &own).await
    }

    /// Whether the store of the assets is there, and that of the open database.
    pub async fn has_assets(&self, pool: &SqlitePool) -> anyhow::Result<bool> {
        let found = self.assets.read().await?;
        Ok(found.is_some() && found == stored(pool).await?)
    }

    /// The places that have neither files nor an ID. Fails if the files of another belong to another
    /// database than that with the ID `id`, or may. `listed` says whether the database knows any
    /// assets.
    async fn unbound(&self, id: Option<&str>, listed: bool) -> anyhow::Result<Vec<&Place>> {
        let mut unbound = Vec::new();
        for (place, listed) in [(&self.assets, listed), (&self.project_files, false)] {
            let (files, database) = (place.at.location(), self.database.display());
            let why = match (place.read().await?, id) {
                (Some(found), Some(id)) if found == id => continue,
                (Some(_), Some(_)) => {
                    format!("The files in {files} belong to another database than {database}.")
                }
                (Some(_), None) => format!(
                    "The files in {files} belong to a database, but {database} is missing or new."
                ),
                (None, _) if !place.is_empty().await? => format!(
                    "The files in {files} have no store ID, so they may belong to another database \
                     than {database}."
                ),
                (None, _) if listed => {
                    format!("There are no files in {files}, but {database} lists some.")
                }
                (None, _) => {
                    unbound.push(place);
                    continue;
                }
            };
            bail!(
                "{why} The server deletes files that its database doesn't list, so it doesn't start. \
                 Check --data and the --s3 options. If shelter.db is lost, `shelter-server restore` gets \
                 it back from its backup. If this database is the right one, run `shelter-server \
                 adopt-store` with the same options, and start again (docs/storage.md, \"The store ID\")."
            );
        }
        Ok(unbound)
    }
}

/// Whether `dir`, a part of the data directory that can have a file system of its own, has the ID of the database.
/// Without one, that file system may not be mounted.
pub(crate) async fn is_marked(pool: &SqlitePool, dir: &Path) -> anyhow::Result<bool> {
    let found = Place::directory(dir.to_owned()).read().await?;
    Ok(found.is_some() && found == stored(pool).await?)
}

/// Creates `dir` with the ID of the database, unless it has another one.
pub(crate) async fn mark(pool: &SqlitePool, dir: &Path) -> anyhow::Result<()> {
    let place = Place::directory(dir.to_owned());
    if place.read().await?.is_some() {
        bail!("{} belongs to another database", dir.display());
    }
    place.write(&load_or_create(pool).await?).await
}

impl Place {
    fn directory(dir: PathBuf) -> Self {
        Self {
            files: vec![dir.clone()],
            at: StoredFiles::Directory(dir),
        }
    }

    async fn read(&self) -> anyhow::Result<Option<String>> {
        read(&self.at, NAME).await
    }

    async fn is_empty(&self) -> anyhow::Result<bool> {
        if self.files.is_empty() {
            return self.at.is_empty_bucket().await;
        }
        let files = self.files.clone();
        tokio::task::spawn_blocking(move || {
            for dir in files {
                if has_file(&dir).with_context(|| format!("failed to list {}", dir.display()))? {
                    return Ok(false);
                }
            }
            Ok(true)
        })
        .await?
    }

    async fn write(&self, id: &str) -> anyhow::Result<()> {
        self.at.write(NAME, format!("{id}\n").into()).await
    }
}

/// Whether there is any file below `dir`.
fn has_file(dir: &Path) -> std::io::Result<bool> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || has_file(&entry.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What the file `name` of `files` says.
async fn read(files: &StoredFiles, name: &str) -> anyhow::Result<Option<String>> {
    let Some(found) = files.read(name, 1024).await? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&found);
    let text = text.with_context(|| format!("{name} in {} is no text", files.location()))?;
    Ok(Some(text.trim().to_owned()))
}

/// The ID of the store `files`, or of a data directory.
pub(crate) async fn of_store(files: &StoredFiles) -> anyhow::Result<Option<String>> {
    read(files, NAME).await
}

/// Gives the data directory `dir` the ID of its database.
pub(crate) async fn mark_data_dir(dir: &Path, id: &str) -> anyhow::Result<()> {
    Place::directory(dir.to_owned()).write(id).await
}

async fn stored(pool: &SqlitePool) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT id FROM shelter_store")
        .fetch_optional(pool)
        .await
}

/// The owner that the database is.
pub(crate) async fn owner(pool: &SqlitePool) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT owner FROM shelter_store_owner")
        .fetch_optional(pool)
        .await
}

/// Makes the database the owner `own` of the store that [`write_owner`] gives it.
pub(crate) async fn set_owner(pool: &SqlitePool, own: &str) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO shelter_store_owner (one, owner) VALUES (1, ?)
         ON CONFLICT DO UPDATE SET owner = excluded.owner",
    )
    .bind(own)
    .execute(pool)
    .await?;
    Ok(())
}

/// Makes `own` the owner of the store `files`. The server of any other one ends.
pub(crate) async fn write_owner(files: &StoredFiles, own: &str) -> anyhow::Result<()> {
    files.write(OWNER, format!("{own}\n").into()).await
}

/// A new ID or owner.
pub(crate) fn random() -> anyhow::Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).context("make a random ID")?;
    Ok(hex::encode(bytes))
}

/// The ID of the database, which gets one if it has none.
pub(crate) async fn load_or_create(pool: &SqlitePool) -> anyhow::Result<String> {
    // Beside many writers, one that doesn't wait for its turn can fail.
    if let Some(id) = stored(pool).await? {
        return Ok(id);
    }
    sqlx::query("INSERT INTO shelter_store (one, id) VALUES (1, ?) ON CONFLICT DO NOTHING")
        .bind(random()?)
        .execute(pool)
        .await?;
    let id = stored(pool).await?;
    id.context("the database keeps no store ID")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::server::storage::Storage;
    use crate::tests::fake_s3::FakeS3;
    use crate::tests::temp_project;

    /// Opens the store in `data` as the serving process does.
    async fn serve(data: &Path, blobs: Blobs) -> anyhow::Result<Storage> {
        Storage::open(&data.join("shelter.db"), blobs, true).await
    }

    async fn close(storage: Storage) {
        storage.assets().close().await;
        storage.pool().close().await;
    }

    fn local(data: &Path) -> Blobs {
        Blobs::Directory(data.join("assets"))
    }

    /// Copies the database, also what is only in its write-ahead log.
    async fn backup(data: &Path, to: &Path) {
        let database = data.join("shelter.db");
        let pool = SqlitePool::connect(database.to_str().unwrap())
            .await
            .unwrap();
        let copy = sqlx::query("VACUUM INTO ?").bind(to.to_str().unwrap());
        copy.execute(&pool).await.unwrap();
        pool.close().await;
    }

    fn lose_database(data: &Path) {
        for name in ["shelter.db", "shelter.db-wal", "shelter.db-shm"] {
            let _ = std::fs::remove_file(data.join(name));
        }
    }

    /// Every file of the store gets older than the collection waits for.
    fn age(dir: &Path) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                age(&path);
            }
            let day = std::time::SystemTime::now() - Duration::from_secs(24 * 60 * 60);
            filetime::set_file_mtime(&path, day.into()).unwrap();
        }
    }

    #[tokio::test]
    async fn a_server_starts_only_beside_the_files_of_its_database() {
        let dir = shelter_testing::temp_dir();
        let data = dir.path();
        let storage = serve(data, local(data)).await.unwrap();
        let project = temp_project(&storage, "alice/tools").await;
        let archive = storage.put_archive(project, b"an archive").await.unwrap();
        let keys = data.join("nix-cache-keys/project");
        std::fs::create_dir_all(&keys).unwrap();
        std::fs::write(keys.join("key"), "secret").unwrap();
        close(storage).await;
        age(&data.join("assets"));
        close(serve(data, local(data)).await.unwrap()).await;

        // A database that is gone is not created again.
        let kept = data.join("backup.db");
        backup(data, &kept).await;
        lose_database(data);
        let err = serve(data, local(data)).await.err().unwrap().to_string();
        assert!(err.contains("is missing or new"), "{err}");
        assert!(!data.join("shelter.db").exists());

        // An empty one, as another command may have created it, is as wrong.
        let command = Storage::open(&data.join("shelter.db"), local(data), false).await;
        close(command.unwrap()).await;
        let err = serve(data, local(data)).await.err().unwrap().to_string();
        assert!(err.contains("is missing or new"), "{err}");

        // So is that of another server.
        let other = shelter_testing::temp_dir();
        close(serve(other.path(), local(other.path())).await.unwrap()).await;
        lose_database(data);
        backup(other.path(), &data.join("shelter.db")).await;
        let err = serve(data, local(data)).await.err().unwrap().to_string();
        assert!(err.contains("belong to another database than"), "{err}");
        // Files without an ID can be anyone's.
        std::fs::remove_file(data.join("assets").join(NAME)).unwrap();
        let err = serve(data, local(data)).await.err().unwrap().to_string();
        assert!(err.contains("have no store ID"), "{err}");

        // Nothing was deleted: the right database still finds everything, once it is told so.
        lose_database(data);
        std::fs::copy(kept, data.join("shelter.db")).unwrap();
        serve(data, local(data)).await.err().unwrap();
        Storage::adopt(&data.join("shelter.db"), local(data))
            .await
            .unwrap();
        let storage = serve(data, local(data)).await.unwrap();
        assert!(
            storage
                .read_archive(project, &archive)
                .await
                .unwrap()
                .is_some()
        );
        assert!(keys.join("key").exists());
        close(storage).await;

        // Nor does it start on an empty store.
        let blobs = Blobs::Directory(data.join("elsewhere"));
        let err = serve(data, blobs).await.err().unwrap().to_string();
        assert!(err.contains("There are no files"), "{err}");
    }

    #[tokio::test]
    async fn a_store_without_an_owner_gets_the_server_that_starts() {
        let dir = shelter_testing::temp_dir();
        let data = dir.path();
        let owner = async |storage: &Storage| {
            storage.check_owner().await.unwrap();
            super::owner(storage.pool()).await.unwrap().unwrap()
        };
        let storage = serve(data, local(data)).await.unwrap();
        // A version from before made both.
        let none = "DELETE FROM shelter_store_owner";
        sqlx::query(none).execute(storage.pool()).await.unwrap();
        std::fs::remove_file(data.join("assets").join(OWNER)).unwrap();
        assert!(storage.check_owner().await.is_err());
        close(storage).await;
        let storage = serve(data, local(data)).await.unwrap();
        let first = owner(&storage).await;
        close(storage).await;

        // The next start is that of the same one, also if the store lost the file.
        for _ in 0..2 {
            let storage = serve(data, local(data)).await.unwrap();
            assert_eq!(owner(&storage).await, first);
            std::fs::remove_file(data.join("assets").join(OWNER)).unwrap();
            // Until then, it deletes nothing, but goes on.
            let error = storage.check_owner().await.unwrap_err();
            assert!(!error.is::<TakenOver>(), "{error:#}");
            close(storage).await;
        }
        // A database from before that comes back is not the owner.
        let storage = serve(data, local(data)).await.unwrap();
        sqlx::query(none).execute(storage.pool()).await.unwrap();
        assert!(storage.check_owner().await.unwrap_err().is::<TakenOver>());
        close(storage).await;
        assert!(
            serve(data, local(data))
                .await
                .err()
                .unwrap()
                .is::<TakenOver>()
        );
        Storage::adopt(&data.join("shelter.db"), local(data))
            .await
            .unwrap();
        let storage = serve(data, local(data)).await.unwrap();
        assert_ne!(owner(&storage).await, first);
        close(storage).await;
    }

    #[tokio::test]
    async fn the_files_of_projects_keep_a_new_database_out_too() {
        let dir = shelter_testing::temp_dir();
        let data = dir.path();
        let state = data.join("effect-state/project");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("state"), "x").unwrap();
        let err = serve(data, local(data)).await.err().unwrap().to_string();
        assert!(err.contains("have no store ID"), "{err}");
        assert!(!data.join("shelter.db").exists());
    }

    #[tokio::test]
    async fn a_bucket_keeps_the_id_too() {
        let s3 = FakeS3::start().await;
        let (first, second) = (shelter_testing::temp_dir(), shelter_testing::temp_dir());
        for _ in 0..2 {
            close(serve(first.path(), s3.blobs()).await.unwrap()).await;
        }
        assert_eq!(s3.names(), [NAME, OWNER]);
        let err = serve(second.path(), s3.blobs())
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("is missing or new"), "{err}");
        assert!(!second.path().join("shelter.db").exists());

        s3.clear();
        s3.put("6e61/upload", "x");
        let err = serve(second.path(), s3.blobs())
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("have no store ID"), "{err}");
    }
}
