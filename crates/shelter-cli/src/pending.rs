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

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Context as _;
use serde::Deserialize;
use serde::Serialize;

use crate::remotes::write_atomic;

/// Uploads older than this are not reused (the server may have collected
/// unpublished packs by then).
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct PendingFile {
    #[serde(default)]
    uploads: Vec<PendingUpload>,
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

/// The pending uploads of one remote.
pub struct PendingPacks {
    path: PathBuf,
    pub uploads: Vec<PendingUpload>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl PendingPacks {
    /// Loads the uploads recorded for `remote`, dropping expired ones.
    pub fn load(repo_path: &Path, remote: &str) -> anyhow::Result<Self> {
        let path = repo_path
            .join("shelter")
            .join("pending")
            .join(format!("{remote}.toml"));
        let file: PendingFile = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).unwrap_or_default(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => PendingFile::default(),
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", path.display()));
            }
        };
        let cutoff = now().saturating_sub(MAX_AGE.as_secs());
        let uploads = file
            .uploads
            .into_iter()
            .filter(|upload| upload.uploaded_at >= cutoff)
            .collect();
        Ok(Self { path, uploads })
    }

    fn save(&self) -> anyhow::Result<()> {
        if self.uploads.is_empty() {
            return match std::fs::remove_file(&self.path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                    Err(err).with_context(|| format!("failed to remove {}", self.path.display()))
                }
                _ => Ok(()),
            };
        }
        let file = PendingFile {
            uploads: self.uploads.clone(),
        };
        write_atomic(&self.path, toml::to_string(&file)?.as_bytes())
    }

    /// Records packs that were uploaded but not yet published.
    pub fn record(&mut self, packs: Vec<String>, commits: Vec<String>) -> anyhow::Result<()> {
        self.uploads.push(PendingUpload {
            packs,
            commits,
            uploaded_at: now(),
        });
        self.save()
    }

    /// Forgets the uploads at `indices`.
    pub fn remove(&mut self, indices: &[usize]) -> anyhow::Result<()> {
        let mut index = 0;
        self.uploads.retain(|_| {
            let keep = !indices.contains(&index);
            index += 1;
            keep
        });
        self.save()
    }

    /// Forgets the uploads that hold any of the packs `pack_ids` (after the
    /// server reported one of them unknown).
    pub fn forget_packs(&mut self, pack_ids: &[String]) -> anyhow::Result<()> {
        self.uploads
            .retain(|upload| !upload.packs.iter().any(|pack| pack_ids.contains(pack)));
        self.save()
    }

    /// Forgets every upload (after an accepted push published them).
    pub fn clear(&mut self) -> anyhow::Result<()> {
        self.uploads.clear();
        self.save()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_expiry() {
        let dir = std::env::temp_dir().join(format!("shelter-pending-test-{}", std::process::id()));
        let mut pending = PendingPacks::load(&dir, "origin").unwrap();
        assert!(pending.uploads.is_empty());
        pending
            .record(vec!["p1".into()], vec!["c1".into()])
            .unwrap();
        pending.uploads.push(PendingUpload {
            packs: vec!["old".into()],
            commits: vec![],
            uploaded_at: 0,
        });
        pending.save().unwrap();
        let mut loaded = PendingPacks::load(&dir, "origin").unwrap();
        assert_eq!(loaded.uploads.len(), 1);
        assert_eq!(loaded.uploads[0].packs, vec!["p1".to_owned()]);
        loaded.remove(&[0]).unwrap();
        assert!(!loaded.path.exists());
        std::fs::remove_dir_all(&dir).ok();
    }
}
