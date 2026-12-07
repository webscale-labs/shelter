//! Secret keys on disk: 32 bytes in hex, in a file only its owner can read.

use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use anyhow::Context as _;

/// A key that [`load_or_create`] read or created.
pub struct KeyFile {
    pub key: [u8; 32],
    /// The file did not exist, and this call created it.
    pub created: bool,
}

/// The key in the file at `path`, or a new random key that it writes to a new file there with
/// mode `0600`. The file is created exclusively, so a process that loses a race to create it
/// reads the winner's key.
pub fn load_or_create(path: &Path) -> anyhow::Result<KeyFile> {
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|err| anyhow::anyhow!("random key failed: {err}"))?;
    let created = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path);
    match created {
        Ok(mut file) => {
            file.write_all(format!("{}\n", hex::encode(key)).as_bytes())
                .and_then(|()| file.sync_all())
                .with_context(|| format!("failed to write {}", path.display()))?;
            Ok(KeyFile { key, created: true })
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(KeyFile {
            key: read(path)?,
            created: false,
        }),
        Err(err) => Err(err).with_context(|| format!("failed to create {}", path.display())),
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
