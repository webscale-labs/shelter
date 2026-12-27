//! Secret keys on disk: 32 bytes in hex, in a file only its owner can read.

use std::fs::{File, Permissions};
use std::io::ErrorKind;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use anyhow::Context as _;
use tempfile::NamedTempFile;

/// A key that [`load_or_create`] read or created.
pub struct KeyFile {
    pub key: [u8; 32],
    /// The file did not exist, and this call created it.
    pub created: bool,
}

/// The key in the file at `path`, or a new random key that it writes to a new file there with
/// mode `0600`. The file appears with its content or not at all, so of several callers that
/// create it at once, all get the key of the one that won, and a crash leaves no empty file.
pub fn load_or_create(path: &Path) -> anyhow::Result<KeyFile> {
    if path
        .try_exists()
        .with_context(|| format!("failed to look for {}", path.display()))?
    {
        return Ok(KeyFile {
            key: read(path)?,
            created: false,
        });
    }
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|err| anyhow::anyhow!("random key failed: {err}"))?;
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let write = || -> std::io::Result<NamedTempFile> {
        let mut file = tempfile::Builder::new()
            .prefix(".new-key-")
            .permissions(Permissions::from_mode(0o600))
            .tempfile_in(dir)?;
        file.write_all(format!("{}\n", hex::encode(key)).as_bytes())?;
        file.as_file().sync_all()?;
        Ok(file)
    };
    let file = write().with_context(|| format!("failed to write {}", path.display()))?;
    match file.persist_noclobber(path) {
        Ok(_) => {
            File::open(dir)
                .and_then(|dir| dir.sync_all())
                .with_context(|| format!("failed to write {}", path.display()))?;
            Ok(KeyFile { key, created: true })
        }
        Err(err) if err.error.kind() == ErrorKind::AlreadyExists => Ok(KeyFile {
            key: read(path)?,
            created: false,
        }),
        Err(err) => Err(err.error).with_context(|| format!("failed to create {}", path.display())),
    }
}

fn read(path: &Path) -> anyhow::Result<[u8; 32]> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let bytes =
        hex::decode(text.trim()).with_context(|| format!("invalid hex in {}", path.display()))?;
    bytes.try_into().map_err(|bytes: Vec<u8>| {
        anyhow::anyhow!(
            "{} must contain 32 bytes (64 hex chars), not {}",
            path.display(),
            bytes.len()
        )
    })
}
