//! The store ID: a random name that a database shares with the files it describes.
//!
//! The serving process deletes the files that its database doesn't list, so the files of another
//! database would all go: with a mistyped `--data`, another bucket, or a `shelter.db` that is gone and
//! was created again. So the database, the asset store (the directory `assets/` or the bucket), and the
//! data directory, for the files of [`project_data`](crate::server::project_data), all keep the same ID,
//! and a server that finds another one, or none beside files, doesn't start. The directory with the data of apps
//! has the ID once more, as it can have a file system of its own ([`is_marked`]). `shelter-server
//! adopt-store` is the way out: it gives them the ID of the database.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use rusty_s3::actions::ListObjectsV2;
use rusty_s3::{Bucket, Credentials, S3Action as _, UrlStyle};
use treat::assets::sqlx::{self, SqlitePool};

use crate::server::project_data::{self, ProjectFiles};
use crate::server::storage::Blobs;

/// The file, and the key in a bucket, with the ID. The asset service leaves names alone that it didn't
/// write.
const NAME: &str = "store-id";

/// How long a request to the S3 server may take.
const REQUEST: Duration = Duration::from_secs(30);

/// A place with files that the database describes.
enum Place {
    Local {
        /// Where the ID is.
        dir: PathBuf,
        /// The directories with the files.
        files: Vec<PathBuf>,
    },
    Bucket {
        bucket: Box<Bucket>,
        credentials: Credentials,
        client: reqwest::Client,
        location: String,
    },
}

/// The places whose files a database describes.
pub(crate) struct Places {
    database: PathBuf,
    assets: Place,
    project_files: Place,
}

impl Places {
    /// Those of the `database` in `data_dir` with `blobs`.
    pub fn new(database: &Path, data_dir: &Path, blobs: &Blobs) -> anyhow::Result<Self> {
        let assets = match blobs {
            Blobs::Directory(root) => Place::directory(root.clone()),
            Blobs::S3 {
                endpoint,
                bucket,
                region,
                access_key,
                secret_key,
            } => Place::Bucket {
                location: format!("the bucket {bucket} at {endpoint}"),
                bucket: Box::new(Bucket::new(
                    endpoint.parse().context("invalid URL of the S3 server")?,
                    UrlStyle::Path,
                    bucket.clone(),
                    region.clone(),
                )?),
                credentials: Credentials::new(access_key.clone(), secret_key.clone()),
                client: reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(REQUEST)
                    .build()?,
            },
        };
        Ok(Self {
            database: database.to_owned(),
            assets,
            project_files: Place::Local {
                dir: data_dir.to_owned(),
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
        if unbound.is_empty() {
            return Ok(());
        }
        // The database first: after a stop in between, the places are still empty.
        let id = load_or_create(pool).await?;
        for place in unbound {
            place.write(&id).await?;
        }
        Ok(())
    }

    /// Makes the files those of the open database, whosever they were.
    pub async fn adopt(&self, pool: &SqlitePool) -> anyhow::Result<()> {
        let id = load_or_create(pool).await?;
        for place in [&self.assets, &self.project_files] {
            place.write(&id).await?;
        }
        if let Place::Local { dir, .. } = &self.project_files {
            let apps = ProjectFiles::AppData.root(dir);
            if tokio::fs::try_exists(apps.join(NAME)).await? {
                Place::directory(apps).write(&id).await?;
            }
        }
        Ok(())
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
            let (files, database) = (place.location(), self.database.display());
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
                 Check --data and the --s3 options, or restore the shelter.db of these files. If this \
                 database is the right one, run `shelter-server adopt-store` with the same options, \
                 and start again (docs/storage.md, \"The store ID\")."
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
        Self::Local {
            files: vec![dir.clone()],
            dir,
        }
    }

    fn location(&self) -> String {
        match self {
            Self::Local { dir, .. } => dir.display().to_string(),
            Self::Bucket { location, .. } => location.clone(),
        }
    }

    async fn read(&self) -> anyhow::Result<Option<String>> {
        let found = match self {
            Self::Local { dir, .. } => match tokio::fs::read_to_string(dir.join(NAME)).await {
                Ok(id) => id,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("failed to read {NAME} in {}", dir.display()));
                }
            },
            Self::Bucket {
                bucket,
                credentials,
                client,
                ..
            } => {
                let url = bucket.get_object(Some(credentials), NAME).sign(REQUEST);
                let answer = self.send(client.get(url)).await?;
                if answer.status() == reqwest::StatusCode::NOT_FOUND {
                    return Ok(None);
                }
                self.text(answer).await?
            }
        };
        Ok(Some(found.trim().to_owned()))
    }

    async fn is_empty(&self) -> anyhow::Result<bool> {
        match self {
            Self::Local { files, .. } => {
                let files = files.clone();
                tokio::task::spawn_blocking(move || {
                    for dir in files {
                        if has_file(&dir)
                            .with_context(|| format!("failed to list {}", dir.display()))?
                        {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })
                .await?
            }
            Self::Bucket {
                bucket,
                credentials,
                client,
                ..
            } => {
                let mut list = bucket.list_objects_v2(Some(credentials));
                list.with_max_keys(1);
                let answer = self.send(client.get(list.sign(REQUEST))).await?;
                let listed = ListObjectsV2::parse_response(&self.text(answer).await?)
                    .with_context(|| format!("{} sent no list of objects", self.location()))?;
                Ok(listed.contents.is_empty())
            }
        }
    }

    async fn write(&self, id: &str) -> anyhow::Result<()> {
        match self {
            Self::Local { dir, .. } => {
                let (dir, id) = (dir.clone(), id.to_owned());
                tokio::task::spawn_blocking(move || {
                    write_file(&dir, &id)
                        .with_context(|| format!("failed to write {NAME} in {}", dir.display()))
                })
                .await?
            }
            Self::Bucket {
                bucket,
                credentials,
                client,
                ..
            } => {
                let url = bucket.put_object(Some(credentials), NAME).sign(REQUEST);
                let answer = self.send(client.put(url).body(format!("{id}\n"))).await?;
                self.text(answer).await.map(drop)
            }
        }
    }

    /// The answer to `request`. An error doesn't name the URL, which has a signature.
    async fn send(&self, request: reqwest::RequestBuilder) -> anyhow::Result<reqwest::Response> {
        let answer = request.send().await.map_err(reqwest::Error::without_url);
        answer.with_context(|| format!("{} doesn't answer", self.location()))
    }

    async fn text(&self, answer: reqwest::Response) -> anyhow::Result<String> {
        let status = answer.status();
        let text = answer.text().await.map_err(reqwest::Error::without_url)?;
        ensure!(
            status.is_success(),
            "{} refuses requests with {status}: {}",
            self.location(),
            text.chars().take(500).collect::<String>()
        );
        Ok(text)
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

fn write_file(dir: &Path, id: &str) -> std::io::Result<()> {
    use std::io::Write as _;

    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::Builder::new()
        .prefix(".new-store-id-")
        .tempfile_in(dir)?;
    file.write_all(format!("{id}\n").as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(dir.join(NAME))?;
    std::fs::File::open(dir)?.sync_all()
}

async fn stored(pool: &SqlitePool) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT id FROM shelter_store")
        .fetch_optional(pool)
        .await
}

async fn load_or_create(pool: &SqlitePool) -> anyhow::Result<String> {
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|err| anyhow::anyhow!("no random store ID: {err}"))?;
    sqlx::query("INSERT INTO shelter_store (one, id) VALUES (1, ?) ON CONFLICT DO NOTHING")
        .bind(hex::encode(id))
        .execute(pool)
        .await?;
    let id = stored(pool).await?;
    id.context("the database keeps no store ID")
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use bytes::Bytes;
    use parking_lot::Mutex;
    use treat::axum;
    use treat::axum::extract::{Query, State};
    use treat::axum::http::{Method, StatusCode, Uri};
    use treat::axum::response::{IntoResponse as _, Response};

    use super::*;
    use crate::server::storage::Storage;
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

    type Objects = Arc<Mutex<HashMap<String, Bytes>>>;

    async fn s3(
        State(objects): State<Objects>,
        Query(query): Query<HashMap<String, String>>,
        method: Method,
        uri: Uri,
        body: Bytes,
    ) -> Response {
        assert!(query.contains_key("X-Amz-Signature"), "{uri}");
        let key = uri.path().trim_start_matches("/shelter").trim_matches('/');
        let mut objects = objects.lock();
        if method == Method::PUT {
            objects.insert(key.to_owned(), body);
            return StatusCode::OK.into_response();
        }
        if query.contains_key("list-type") {
            let contents: String = (objects.keys().take(1))
                .map(|key| {
                    format!(
                        "<Contents><Key>{key}</Key><LastModified>2026-01-01T00:00:00.000Z</LastModified>\
                         <ETag>e</ETag><Size>1</Size><StorageClass>STANDARD</StorageClass></Contents>"
                    )
                })
                .collect();
            return format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                 <Name>shelter</Name><MaxKeys>1</MaxKeys>{contents}</ListBucketResult>"
            )
            .into_response();
        }
        match objects.get(key) {
            Some(object) => object.clone().into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }

    #[tokio::test]
    async fn a_bucket_keeps_the_id_too() {
        let objects = Objects::default();
        let router = axum::Router::new().fallback(s3).with_state(objects.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let blobs = || Blobs::S3 {
            endpoint: endpoint.clone(),
            bucket: "shelter".into(),
            region: "us-east-1".into(),
            access_key: "key".into(),
            secret_key: "secret".into(),
        };
        let (first, second) = (shelter_testing::temp_dir(), shelter_testing::temp_dir());
        for _ in 0..2 {
            close(serve(first.path(), blobs()).await.unwrap()).await;
        }
        assert!(objects.lock().contains_key(NAME));
        let err = serve(second.path(), blobs())
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("is missing or new"), "{err}");
        assert!(!second.path().join("shelter.db").exists());

        objects.lock().clear();
        objects
            .lock()
            .insert("6e61/upload".into(), Bytes::from_static(b"x"));
        let err = serve(second.path(), blobs())
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("have no store ID"), "{err}");
    }
}
