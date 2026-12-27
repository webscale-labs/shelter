//! Packs uploaded for pushes that haven't been accepted yet.
//!
//! A push uploads packs before it asks the server to move bookmarks. If the
//! push then fails (lost connection, stale bookmark, interrupted command),
//! the uploads are recorded in `.jj/repo/shelter/pending/<remote>.toml` so a
//! retry can name them instead of uploading the same content again:
//!
//! ```toml
//! [[uploads]]
//! packs = ["…"]
//! commits = ["…"]
//! uploaded-at = 1767225600
//! ```
//!
//! A push publishes every commit of the packs it names, so it only names those
//! whose commits it would send anyway. The file changes under `pending.lock`.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Context as _;
use jj_lib::lock::FileLock;
use serde::Deserialize;
use serde::Serialize;

use crate::fsutil;

/// Uploads older than this are not reused (the server may have collected
/// unpublished packs by then).
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct PendingFile {
    #[serde(default)]
    uploads: Vec<PendingUpload>,
}

impl PendingFile {
    fn read(path: &Path) -> anyhow::Result<Self> {
        let mut file: Self = fsutil::read_if_exists(path)?
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_default();
        let cutoff = now().saturating_sub(MAX_AGE.as_secs());
        file.uploads.retain(|upload| upload.uploaded_at >= cutoff);
        Ok(file)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct PendingUpload {
    /// Pack IDs returned by the server.
    pub packs: Vec<String>,
    /// Hex IDs of the commits contained in the packs.
    pub commits: Vec<String>,
    /// Seconds since the Unix epoch.
    pub uploaded_at: u64,
}

pub struct PendingPacks {
    path: PathBuf,
    file: PendingFile,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl PendingPacks {
    /// Loads the uploads recorded for `remote`, dropping expired ones.
    ///
    /// The file only saves re-uploading packs, so one that doesn't parse is
    /// dropped (the next save replaces it) rather than blocking pushes.
    pub fn load(repo_path: &Path, remote: &str) -> anyhow::Result<Self> {
        let path = repo_path
            .join("shelter")
            .join("pending")
            .join(format!("{remote}.toml"));
        let file = PendingFile::read(&path)?;
        Ok(Self { path, file })
    }

    pub fn uploads(&self) -> &[PendingUpload] {
        &self.file.uploads
    }

    /// Applies `change` to what the file has now, with the uploads of other
    /// pushes since [`Self::load`].
    fn update(&mut self, change: impl FnOnce(&mut Vec<PendingUpload>)) -> anyhow::Result<()> {
        let dir = self.path.parent().context("path has no parent directory")?;
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;
        let _lock = FileLock::lock(dir.join("pending.lock"))?;
        self.file = PendingFile::read(&self.path)?;
        change(&mut self.file.uploads);
        if self.file.uploads.is_empty() {
            return fsutil::remove_if_exists(&self.path);
        }
        fsutil::write_atomic(&self.path, toml::to_string(&self.file)?.as_bytes())
    }

    /// Records the uploaded pack `pack` with the commits `commits` (hex IDs).
    pub fn record(&mut self, pack: String, commits: Vec<String>) -> anyhow::Result<()> {
        self.update(|uploads| {
            uploads.push(PendingUpload {
                packs: vec![pack],
                commits,
                uploaded_at: now(),
            });
        })
    }

    /// Forgets the uploads that hold any of the packs `pack_ids`, which the
    /// server published or no longer has.
    pub fn forget(&mut self, pack_ids: &[String]) -> anyhow::Result<()> {
        if pack_ids.is_empty() {
            return Ok(());
        }
        self.update(|uploads| {
            uploads.retain(|upload| !upload.packs.iter().any(|pack| pack_ids.contains(pack)));
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let mut pending = PendingPacks::load(dir.path(), "origin").unwrap();
        let mut other = PendingPacks::load(dir.path(), "origin").unwrap();
        assert!(pending.uploads().is_empty());
        pending.record("p1".into(), vec!["c1".into()]).unwrap();
        pending
            .update(|uploads| {
                uploads.push(PendingUpload {
                    packs: vec!["old".into()],
                    commits: vec![],
                    uploaded_at: 0,
                });
            })
            .unwrap();
        // Two pushes at once keep each other's uploads.
        other.record("p2".into(), vec!["c2".into()]).unwrap();
        let packs = |pending: &PendingPacks| {
            let uploads = pending.uploads().iter();
            uploads
                .flat_map(|upload| upload.packs.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(packs(&other), ["p1", "p2"]);
        let mut loaded = PendingPacks::load(dir.path(), "origin").unwrap();
        assert_eq!(packs(&loaded), ["p1", "p2"]);
        loaded.forget(&["p1".into()]).unwrap();
        assert_eq!(packs(&loaded), ["p2"]);
        loaded.forget(&["p2".into()]).unwrap();
        assert!(!loaded.path.exists());
    }
}
