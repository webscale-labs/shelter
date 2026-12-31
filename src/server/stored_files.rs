//! Files with names of their own in the store, beside the assets: the store ID ([`store_id`]) and the backups of the
//! database ([`backup_store`]). The asset service leaves names alone that it didn't write.
//!
//! [`store_id`]: crate::server::store_id
//! [`backup_store`]: crate::server::backup_store

use std::collections::HashMap;
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, bail};
use bytes::Bytes;
use reqwest::StatusCode;
use rusty_s3::actions::ListObjectsV2;
use rusty_s3::{Bucket, Credentials, S3Action as _, UrlStyle};

use crate::server::ci_cache::blocking;
use crate::server::storage::Blobs;

/// How long a request to the S3 server may take, and a second more for each 32 KiB that it sends or gets.
const REQUEST: Duration = Duration::from_secs(30);
/// How long the signature of a request holds. The clocks of both servers may differ a little.
const SIGNATURE: Duration = Duration::from_secs(15 * 60);

/// How a file starts that is not finished.
const UNFINISHED: &str = ".new-";

/// Where the files are. Each name is a path below it.
#[derive(Clone)]
pub(crate) enum StoredFiles {
    Directory(PathBuf),
    Bucket(Arc<S3>),
}

pub(crate) struct S3 {
    bucket: Bucket,
    credentials: Credentials,
    client: reqwest::Client,
    location: String,
}

/// An asset, for [`StoredFiles::lacking`].
pub(crate) struct Asset {
    /// The path of its project, for people.
    pub project: String,
    pub namespace: String,
    pub digest: String,
    /// The name that its first put gave the bytes. `None` if the store never had them.
    pub upload: Option<String>,
    pub size: Option<u64>,
}

impl StoredFiles {
    pub fn new(blobs: &Blobs) -> anyhow::Result<Self> {
        Ok(match blobs {
            Blobs::Directory(root) => Self::Directory(root.clone()),
            Blobs::S3 {
                endpoint,
                bucket,
                region,
                access_key,
                secret_key,
            } => Self::Bucket(Arc::new(S3 {
                location: format!("the bucket {bucket} at {endpoint}"),
                bucket: Bucket::new(
                    endpoint.parse().context("invalid URL of the S3 server")?,
                    UrlStyle::Path,
                    bucket.clone(),
                    region.clone(),
                )?,
                credentials: Credentials::new(access_key.clone(), secret_key.clone()),
                client: reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()?,
            })),
        })
    }

    pub fn location(&self) -> String {
        match self {
            Self::Directory(root) => root.display().to_string(),
            Self::Bucket(s3) => s3.location.clone(),
        }
    }

    /// The file `name`. `None` if it isn't there, or has more than `most` bytes, which none has that the server wrote.
    pub async fn read(&self, name: &str, most: usize) -> anyhow::Result<Option<Bytes>> {
        let bytes = match self {
            Self::Directory(root) => {
                let path = root.join(name);
                blocking(move || read_file(&path, most)).await?
            }
            Self::Bucket(s3) => {
                let url = s3.bucket.get_object(Some(&s3.credentials), name);
                let request = s3.client.get(url.sign(SIGNATURE)).timeout(limit(most));
                let answer = s3.send(request).await?;
                if answer.status() == StatusCode::NOT_FOUND {
                    return Ok(None);
                }
                let answer = s3.successful(answer).await?;
                if answer
                    .content_length()
                    .is_some_and(|length| length > most as u64)
                {
                    return Ok(None);
                }
                let bytes = answer.bytes().await.map_err(reqwest::Error::without_url);
                Some(bytes.with_context(|| format!("could not read {name}"))?)
            }
        };
        Ok(bytes.filter(|bytes| bytes.len() <= most))
    }

    /// Writes the file `name`, all of it or nothing. Then it outlasts a power cut.
    pub async fn write(&self, name: &str, bytes: Bytes) -> anyhow::Result<()> {
        match self {
            Self::Directory(root) => {
                let (root, file) = (root.clone(), name.to_owned());
                let written = blocking(move || Ok(write_file(&root, &file, &bytes)?)).await;
                written.with_context(|| format!("failed to write {name} in {}", self.location()))
            }
            Self::Bucket(s3) => {
                let url = s3.bucket.put_object(Some(&s3.credentials), name);
                let request = s3
                    .client
                    .put(url.sign(SIGNATURE))
                    .timeout(limit(bytes.len()));
                let answer = s3.send(request.body(bytes)).await?;
                s3.successful(answer).await.map(drop)
            }
        }
    }

    /// Deletes the file `name`, if it is there.
    pub async fn remove(&self, name: &str) -> anyhow::Result<()> {
        match self {
            Self::Directory(root) => {
                let path = root.join(name);
                blocking(move || gone(std::fs::remove_file(&path), &path)).await
            }
            Self::Bucket(s3) => {
                let url = s3.bucket.delete_object(Some(&s3.credentials), name);
                let request = s3.client.delete(url.sign(SIGNATURE)).timeout(REQUEST);
                let answer = s3.send(request).await?;
                if answer.status() == StatusCode::NOT_FOUND {
                    return Ok(());
                }
                s3.successful(answer).await.map(drop)
            }
        }
    }

    /// Deletes all files below the directory `dir`.
    pub async fn remove_dir(&self, dir: &str) -> anyhow::Result<()> {
        if let Self::Directory(root) = self {
            let path = root.join(dir);
            return blocking(move || gone(std::fs::remove_dir_all(&path), &path)).await;
        }
        let mut names = Vec::new();
        let below = format!("{dir}/");
        self.list(&below, |name, _| names.push(name.to_owned()))
            .await?;
        for name in names {
            self.remove(&name).await?;
        }
        Ok(())
    }

    /// Deletes what is not finished below the directory `dir`, as a server left it that ended while it wrote a file. Nobody
    /// may write there at the moment.
    pub async fn remove_unfinished(&self, dir: &str) -> anyhow::Result<()> {
        // A bucket never has half a file.
        let Self::Directory(root) = self else {
            return Ok(());
        };
        let dir = root.join(dir);
        blocking(move || remove_unfinished(&dir)).await
    }

    /// Gives each finished file below `prefix`, which is empty or ends with `/`, to `each`, with its size.
    pub async fn list(&self, prefix: &str, mut each: impl FnMut(&str, u64)) -> anyhow::Result<()> {
        let s3 = match self {
            Self::Directory(root) => {
                let (root, prefix) = (root.clone(), prefix.to_owned());
                let found = blocking(move || {
                    let mut found = Vec::new();
                    list_files(&root, &prefix, &mut found)?;
                    Ok(found)
                });
                for (name, size) in found.await? {
                    each(&name, size);
                }
                return Ok(());
            }
            Self::Bucket(s3) => s3,
        };
        let mut token: Option<String> = None;
        loop {
            let mut list = s3.bucket.list_objects_v2(Some(&s3.credentials));
            list.with_prefix(prefix);
            if let Some(token) = token.take() {
                list.with_continuation_token(token);
            }
            let page = s3.list(&list).await?;
            for file in &page.contents {
                each(&file.key, file.size.unwrap_or_default());
            }
            token = page.next_continuation_token;
            if token.is_none() {
                return Ok(());
            }
        }
    }

    /// Those of `needed` whose bytes are not in the store, or not all of them.
    pub async fn lacking(&self, mut needed: Vec<Asset>) -> anyhow::Result<Vec<Asset>> {
        // As the asset service names them.
        let segment = |asset: &Asset| format!("n{}", hex::encode(&asset.namespace));
        let fits = |asset: &Asset, size: u64| asset.size.is_none_or(|expected| expected == size);
        if let Self::Directory(root) = self {
            let root = root.clone();
            return blocking(move || {
                let mut lacking = Vec::new();
                for asset in needed {
                    let is_there = match &asset.upload {
                        None => false,
                        Some(upload) => {
                            let dir = root.join(segment(&asset)).join(&asset.digest);
                            match std::fs::metadata(dir.join(upload)) {
                                Ok(meta) => fits(&asset, meta.len()),
                                Err(error) if error.kind() == ErrorKind::NotFound => false,
                                Err(error) => return Err(error.into()),
                            }
                        }
                    };
                    if !is_there {
                        lacking.push(asset);
                    }
                }
                Ok(lacking)
            })
            .await;
        }
        let mut lacking: Vec<Asset> = needed
            .extract_if(.., |asset| asset.upload.is_none())
            .collect();
        // One list has a thousand names, and costs as much as a look at one of them.
        let name = |asset: &Asset| {
            let upload = asset.upload.as_deref().unwrap_or_default();
            format!("{}/{upload}", segment(asset))
        };
        let mut wanted: HashMap<String, Asset> = needed
            .into_iter()
            .map(|asset| (name(&asset), asset))
            .collect();
        self.list("", |name, size| {
            if wanted.get(name).is_some_and(|asset| fits(asset, size)) {
                wanted.remove(name);
            }
        })
        .await?;
        lacking.extend(wanted.into_values());
        Ok(lacking)
    }

    /// Whether a bucket has nothing at all. A directory can have more in it than these files.
    pub async fn is_empty_bucket(&self) -> anyhow::Result<bool> {
        let Self::Bucket(s3) = self else {
            return Ok(false);
        };
        let mut list = s3.bucket.list_objects_v2(Some(&s3.credentials));
        list.with_max_keys(1);
        Ok(s3.list(&list).await?.contents.is_empty())
    }
}

/// How long a request with `bytes` bytes may take.
fn limit(bytes: usize) -> Duration {
    REQUEST + Duration::from_secs((bytes >> 15) as u64)
}

impl S3 {
    /// The answer to `request`. An error doesn't name the URL, which has a signature.
    async fn send(&self, request: reqwest::RequestBuilder) -> anyhow::Result<reqwest::Response> {
        let answer = request.send().await.map_err(reqwest::Error::without_url);
        answer.with_context(|| format!("{} doesn't answer", self.location))
    }

    async fn successful(&self, answer: reqwest::Response) -> anyhow::Result<reqwest::Response> {
        let status = answer.status();
        if status.is_success() {
            return Ok(answer);
        }
        let text = answer.text().await.unwrap_or_default();
        bail!(
            "{} refuses requests with {status}: {}",
            self.location,
            text.chars().take(500).collect::<String>()
        )
    }

    async fn list(
        &self,
        list: &ListObjectsV2<'_>,
    ) -> anyhow::Result<rusty_s3::actions::ListObjectsV2Response> {
        let request = self.client.get(list.sign(SIGNATURE)).timeout(REQUEST);
        let answer = self.successful(self.send(request).await?).await;
        let answer = answer
            .context("could not list the bucket, which the S3 user has to be allowed to do")?;
        let text = answer.text().await.map_err(reqwest::Error::without_url)?;
        ListObjectsV2::parse_response(&text)
            .with_context(|| format!("{} sent no list of objects", self.location))
    }
}

fn read_file(path: &Path, most: usize) -> anyhow::Result<Option<Bytes>> {
    let file = match std::fs::File::open(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        file => file.with_context(|| format!("failed to read {}", path.display()))?,
    };
    let mut bytes = Vec::new();
    // One more, to see that there is more.
    file.take(most as u64 + 1).read_to_end(&mut bytes)?;
    Ok(Some(bytes.into()))
}

fn write_file(root: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    let path = root.join(name);
    let dir = path.parent().expect("a file is in a directory");
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::Builder::new()
        .prefix(UNFINISHED)
        .tempfile_in(dir)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(&path)?;
    // The name, and those of the directories above it, which may be new.
    for dir in dir.ancestors().take_while(|dir| dir.starts_with(root)) {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Deletes the unfinished files below `dir`, and the directories that have none then.
fn remove_unfinished(dir: &Path) -> anyhow::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            remove_unfinished(&path)?;
            // It stays if it has files.
            let _ = std::fs::remove_dir(&path);
        } else if entry.file_name().to_string_lossy().starts_with(UNFINISHED) {
            gone(std::fs::remove_file(&path), &path)?;
        }
    }
    Ok(())
}

fn list_files(root: &Path, dir: &str, found: &mut Vec<(String, u64)>) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(root.join(dir)) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if entry.file_type()?.is_dir() {
            list_files(root, &format!("{dir}{name}/"), found)?;
        } else if !name.starts_with(UNFINISHED) {
            found.push((format!("{dir}{name}"), entry.metadata()?.len()));
        }
    }
    Ok(())
}

/// What is gone already is as good as deleted.
fn gone(removed: std::io::Result<()>, path: &Path) -> anyhow::Result<()> {
    match removed {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        removed => removed.with_context(|| format!("could not delete {}", path.display())),
    }
}
