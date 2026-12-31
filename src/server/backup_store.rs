//! The backups of the database in the store: what their files are called, and how they are written and read.
//! [`database_backups`](crate::server::database_backups) says when.
//!
//! ```text
//! database/parts/<name>/00000, 00001, …   a tar, as `backup_format` seals it, cut into parts of 16 MiB
//! database/index/<name>                   JSON (`Index`), written last
//! name = <the number, ten digits>-<16 random hex digits>
//! ```
//!
//! A backup counts only with its index. The key of the tar is in there, encrypted with `secrets.key` and bound to the
//! store and the name. So nobody without that file can read a backup, change it, or pass it off as a newer one.
//!
//! The tar has `shelter.db` and the small files that nobody can make again, but never `secrets.key`: whoever has both
//! can read every secret.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use anyhow::{Context as _, ensure};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::server::app_backups::Broken;
use crate::server::backup_format::{self, KEY_BYTES};
use crate::server::project_data::ProjectFiles;
use crate::server::secrets::SecretVault;
use crate::server::stored_files::StoredFiles;

/// The directory of all of them.
pub(crate) const DATABASE: &str = "database";
const PARTS: &str = "database/parts/";
const INDEX: &str = "database/index/";
/// The file of the database, in a backup as in the data directory.
pub(crate) const FILE: &str = "shelter.db";

const VERSION: u32 = 1;
/// Bytes of a part. The last one can have less.
const PART: usize = 16 << 20;
const MAX_INDEX: usize = 64 << 10;
/// The server makes no directories below each other that are nearly as many as this. Links can.
const MAX_DEPTH: usize = 16;

/// The name of a backup. A newer one has a higher number.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Name {
    pub number: i64,
    random: String,
}

impl Name {
    pub fn new(number: i64) -> anyhow::Result<Self> {
        let mut random = [0; 8];
        getrandom::fill(&mut random).context("make a name")?;
        Ok(Self {
            number,
            random: hex::encode(random),
        })
    }

    pub fn parse(name: &str) -> Option<Self> {
        let (number, random) = name.split_once('-')?;
        let parsed = Self {
            number: number.parse().ok()?,
            random: random.to_owned(),
        };
        let is_random = random.len() == 16 && random.bytes().all(|byte| byte.is_ascii_hexdigit());
        (is_random && parsed.to_string() == name).then_some(parsed)
    }

    fn index(&self) -> String {
        format!("{INDEX}{self}")
    }

    fn part(&self, number: usize) -> String {
        format!("{PARTS}{self}/{number:05}")
    }
}

impl std::fmt::Display for Name {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:010}-{}", self.number, self.random)
    }
}

/// The file `database/index/<name>`.
#[derive(Serialize, Deserialize)]
struct Index {
    version: u32,
    /// The store ID.
    store: String,
    /// Which `secrets.key` opens it: [`SecretVault::fingerprint`].
    key: String,
    /// [`Backup`] as JSON, encrypted, in hex.
    sealed: String,
}

/// What the index of a backup says of it.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Backup {
    /// When the database was as in the backup, in milliseconds since the epoch.
    pub made_at: i64,
    /// Bytes of its files in the store.
    pub bytes: u64,
    /// Bytes that it takes once it is unpacked.
    pub unpacked: u64,
    parts: usize,
    /// In hex, like the hash of the tar.
    key: String,
    sha256: String,
}

/// What the store has of backups.
#[derive(Default)]
pub(crate) struct Found {
    /// Those with an index.
    pub complete: Vec<Name>,
    /// Those that only have parts.
    pub unfinished: Vec<Name>,
}

/// The place of the backups of one server.
pub(crate) struct BackupStore {
    files: StoredFiles,
    vault: Arc<SecretVault>,
    store_id: String,
    /// Bytes of a part.
    part: usize,
}

impl BackupStore {
    pub fn new(files: StoredFiles, vault: Arc<SecretVault>, store_id: String) -> Self {
        Self {
            files,
            vault,
            store_id,
            part: PART,
        }
    }

    #[cfg(test)]
    pub fn with_part(self, part: usize) -> Self {
        Self { part, ..self }
    }

    /// What the key of the backup `name` is encrypted for.
    fn bound_to(&self, name: &Name) -> String {
        format!("database/{}/{name}", self.store_id)
    }

    pub fn files(&self) -> &StoredFiles {
        &self.files
    }

    /// What `files` has of backups, each in the order of the numbers. That needs no key.
    pub async fn find(files: &StoredFiles) -> anyhow::Result<Found> {
        // Parts by their backup. An index that comes after them makes it complete.
        let mut found: BTreeMap<Name, bool> = BTreeMap::new();
        let below = format!("{DATABASE}/");
        files
            .list(&below, |file, _| {
                let index = file.strip_prefix(INDEX).and_then(Name::parse);
                let part = file
                    .strip_prefix(PARTS)
                    .and_then(|part| part.split_once('/'));
                if let Some(name) = index {
                    found.insert(name, true);
                } else if let Some(name) = part.and_then(|(name, _)| Name::parse(name)) {
                    found.entry(name).or_default();
                }
            })
            .await?;
        let mut all = Found::default();
        for (name, is_complete) in found {
            match is_complete {
                true => all.complete.push(name),
                false => all.unfinished.push(name),
            }
        }
        Ok(all)
    }

    /// The newest one of `names`, which are in the order of their numbers, that a server with this key made for this store.
    /// Whoever can write there can put others beside it.
    pub async fn newest(&self, names: &[Name]) -> anyhow::Result<Option<(Name, Backup)>> {
        for name in names.iter().rev() {
            match self.index(name).await {
                Ok(backup) => return Ok(Some((name.clone(), backup))),
                Err(error) if error.is::<Broken>() => {}
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    /// Whether the store has the index of the backup `name`, whatever its list says.
    pub async fn has_index(&self, name: &Name) -> anyhow::Result<bool> {
        Ok(self.files.read(&name.index(), MAX_INDEX).await?.is_some())
    }

    /// The start of the SHA-256 of the `secrets.key` that opens the backup `name`, if its index says so.
    pub async fn needed_key(files: &StoredFiles, name: &Name) -> anyhow::Result<Option<String>> {
        let index = files.read(&name.index(), MAX_INDEX).await?;
        let index = index.and_then(|index| serde_json::from_slice::<Index>(&index).ok());
        Ok(index.map(|index| index.key))
    }

    /// Writes the parts of the backup `name`: the copy `database`, and the small files of `data_dir`. It counts only once
    /// [`Self::finish`] wrote its index.
    pub async fn write(
        &self,
        name: &Name,
        made_at: i64,
        database: PathBuf,
        data_dir: PathBuf,
    ) -> anyhow::Result<Backup> {
        let mut key = [0; KEY_BYTES];
        getrandom::fill(&mut key).context("make a key")?;
        let (out, mut parts) = mpsc::channel(1);
        let mut out = Cut {
            part: Vec::new(),
            size: self.part,
            out,
        };
        let packing = tokio::task::spawn_blocking(move || {
            let mut unpacked = 0;
            let sha256 = backup_format::seal(&key, &mut out, |data| {
                unpacked = archive(data, &database, &data_dir)?;
                Ok(())
            })?;
            // The reader of the parts sees no difference between this end and an error.
            out.send()?;
            anyhow::Ok((sha256, unpacked))
        });
        let mut sizes = Vec::new();
        while let Some(part) = parts.recv().await {
            sizes.push(part.len() as u64);
            self.files.write(&name.part(sizes.len() - 1), part).await?;
        }
        let (sha256, unpacked) = packing.await?.context("pack the copy")?;
        let mut stored = vec![None; sizes.len()];
        let below = format!("{PARTS}{name}/");
        let mut see = |file: &str, size| {
            let number = file.strip_prefix(&below).and_then(|file| file.parse().ok());
            if let Some(stored) = number.and_then(|number: usize| stored.get_mut(number)) {
                *stored = Some(size);
            }
        };
        self.files.list(&below, &mut see).await?;
        ensure!(
            stored
                .iter()
                .zip(&sizes)
                .all(|(stored, size)| *stored == Some(*size)),
            "the store doesn't have all that it took"
        );
        Ok(Backup {
            made_at,
            bytes: sizes.iter().sum(),
            unpacked,
            parts: sizes.len(),
            key: hex::encode(key),
            sha256: hex::encode(sha256),
        })
    }

    /// Writes the index of `name`, whose parts [`Self::write`] wrote.
    pub async fn finish(&self, name: &Name, backup: &Backup) -> anyhow::Result<()> {
        let sealed = serde_json::to_vec(backup)?;
        let index = Index {
            version: VERSION,
            store: self.store_id.clone(),
            key: self.vault.fingerprint(),
            sealed: hex::encode(self.vault.encrypt(&self.bound_to(name), &sealed)?),
        };
        let index = serde_json::to_vec(&index)?;
        self.files.write(&name.index(), index.into()).await
    }

    /// Reads the index of `name`. The error is [`Broken`] if that can't be the right one.
    pub async fn index(&self, name: &Name) -> anyhow::Result<Backup> {
        let index = self.files.read(&name.index(), MAX_INDEX).await?;
        let read = |index: Option<Bytes>| {
            let index = index.context("it has no index")?;
            let index: Index = serde_json::from_slice(&index).context("its index is damaged")?;
            ensure!(
                index.version == VERSION,
                "it is of another version of Shelter"
            );
            ensure!(index.store == self.store_id, "it is of another store");
            let key = self.vault.fingerprint();
            ensure!(
                index.key == key,
                "it needs the secrets.key whose SHA-256 begins with {}, and this one's begins with {key}",
                index.key.chars().take(16).collect::<String>()
            );
            let sealed = hex::decode(&index.sealed).context("its index is damaged")?;
            let backup = self.vault.decrypt(&self.bound_to(name), &sealed);
            let backup = backup.context("its index is damaged, or of another backup")?;
            anyhow::Ok(serde_json::from_slice(&backup)?)
        };
        read(index).context(Broken)
    }

    /// Unpacks `backup` with the name `name` into the empty directory `to`. The error is [`Broken`] if the backup is
    /// damaged, and not only this server or the way to the store. Unless this succeeds, what is in `to` is worthless.
    pub async fn unpack(&self, name: &Name, backup: &Backup, to: PathBuf) -> anyhow::Result<()> {
        let (out, parts) = mpsc::channel(1);
        let (mut key, sha256) = ([0; KEY_BYTES], hex::decode(&backup.sha256)?);
        hex::decode_to_slice(&backup.key, &mut key)?;
        let unpacking = tokio::task::spawn_blocking(move || {
            let joined = Joined {
                parts,
                part: Bytes::new(),
            };
            backup_format::open(&key, joined, &sha256, |data| extract(data, &to))
        });
        let feed = async {
            for number in 0..backup.parts {
                let part = self.files.read(&name.part(number), self.part).await?;
                let part = part.with_context(|| format!("its part {number} is gone or damaged"));
                if out.send(part.context(Broken)?).await.is_err() {
                    break;
                }
            }
            anyhow::Ok(())
        };
        let fed = feed.await;
        // Ends the unpacking.
        drop(out);
        let unpacked = unpacking.await?;
        fed?;
        unpacked.map_err(|error| match is_of_this_machine(&error) {
            true => error,
            false => error.context(Broken),
        })
    }

    /// Deletes the backup `name` in `files`, or what there is of it.
    pub async fn remove(files: &StoredFiles, name: &Name) -> anyhow::Result<()> {
        files.remove(&name.index()).await?;
        files.remove_dir(&format!("{PARTS}{name}")).await
    }
}

/// Whether the system refused something, such as a write to a full disk.
fn is_of_this_machine(error: &anyhow::Error) -> bool {
    let mut causes = error.chain();
    causes.any(|cause| {
        let cause = cause.downcast_ref::<io::Error>();
        cause.is_some_and(|cause| cause.raw_os_error().is_some())
    })
}

/// Sends what is written on in parts of `size` bytes.
struct Cut {
    part: Vec<u8>,
    size: usize,
    out: mpsc::Sender<Bytes>,
}

impl Cut {
    fn send(&mut self) -> io::Result<()> {
        if self.part.is_empty() {
            return Ok(());
        }
        let part = std::mem::take(&mut self.part);
        let sent = self.out.blocking_send(part.into());
        sent.map_err(|_| io::Error::other("nobody stores it"))
    }
}

impl Write for Cut {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.part.is_empty() {
            self.part.reserve_exact(self.size);
        }
        let length = bytes.len().min(self.size - self.part.len());
        self.part.extend_from_slice(&bytes[..length]);
        if self.part.len() == self.size {
            self.send()?;
        }
        Ok(length)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Reads the parts that arrive, one after the other.
struct Joined {
    parts: mpsc::Receiver<Bytes>,
    part: Bytes,
}

impl Read for Joined {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        while self.part.is_empty() {
            match self.parts.blocking_recv() {
                Some(part) => self.part = part,
                None => return Ok(0),
            }
        }
        let length = bytes.len().min(self.part.len());
        bytes[..length].copy_from_slice(&self.part.split_to(length));
        Ok(length)
    }
}

/// Writes the tar with the copy `database` and the small files of `data_dir`. Gives the bytes of all files.
fn archive(out: &mut dyn Write, database: &Path, data_dir: &Path) -> anyhow::Result<u64> {
    let mut tar = tar::Builder::new(out);
    let mut size = add(&mut tar, database, Path::new(FILE))?;
    // After the copy: a file that is newer than it does no harm, but one that is missing would.
    let small = [
        data_dir.join("auth.key"),
        data_dir.join("commit-signing.key"),
        ProjectFiles::CacheKey.root(data_dir),
        ProjectFiles::EffectState.root(data_dir),
    ];
    let mut waiting = Vec::from(small);
    while let Some(path) = waiting.pop() {
        // Also what is behind a link, such as on another disk: the server follows it, too.
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                ensure!(
                    path.components().count() < data_dir.components().count() + MAX_DEPTH,
                    "{} leads to itself",
                    path.display()
                );
                for entry in std::fs::read_dir(&path)? {
                    waiting.push(entry?.path());
                }
            }
            Ok(meta) if meta.is_file() => {
                size += add(&mut tar, &path, path.strip_prefix(data_dir)?)?;
            }
            Ok(_) => {}
            // A project can be deleted right now. But the disk that a link leads to must be there.
            Err(error) if error.kind() == ErrorKind::NotFound && !path.is_symlink() => {}
            Err(error) => {
                return Err(error).with_context(|| format!("read {}", path.display()));
            }
        }
    }
    tar.finish()?;
    Ok(size)
}

/// Adds the file `path` as `name`. The server never changes such a file, but replaces it.
fn add(tar: &mut tar::Builder<&mut dyn Write>, path: &Path, name: &Path) -> anyhow::Result<u64> {
    let file = match File::open(path) {
        Err(error) if error.kind() == ErrorKind::NotFound && name != Path::new(FILE) => {
            return Ok(0);
        }
        file => file.with_context(|| format!("read {}", path.display()))?,
    };
    let meta = file.metadata()?;
    let size = meta.len();
    let mut header = tar::Header::new_gnu();
    header.set_size(size);
    header.set_mode(0o600);
    let changed = meta.modified()?.duration_since(UNIX_EPOCH);
    header.set_mtime(changed.unwrap_or_default().as_secs());
    tar.append_data(&mut header, name, file.take(size))?;
    Ok(size)
}

/// Unpacks the tar `data` into `to`.
fn extract(data: &mut dyn Read, to: &Path) -> anyhow::Result<()> {
    let mut tar = tar::Archive::new(&mut *data);
    for entry in tar.entries()? {
        let mut entry = entry?;
        ensure!(entry.header().entry_type().is_file(), "it has a wrong file");
        ensure!(entry.unpack_in(to)?, "it has a file with a wrong name");
    }
    // The padding after the last file.
    io::copy(data, &mut io::sink())?;
    Ok(())
}
