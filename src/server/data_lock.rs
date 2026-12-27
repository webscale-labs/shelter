//! The lock of the data directory, which one serving process holds.
//!
//! A server that starts repairs what the last one left behind: it ends interrupted jobs and removes
//! files that nothing uses. Beside a running server, that would end jobs that still run.

use std::fs::{File, TryLockError};
use std::path::Path;

use anyhow::{Context as _, bail};

/// Its file. The lock is of the open file, so it ends with the process, and the file stays.
const NAME: &str = "server.lock";

/// Takes the lock of `data_dir` for as long as the result lives. Fails if another server has it.
/// Commands that may run beside a server don't take it.
///
/// `None` in a session of `treat dev`, which starts the next process while the last one still
/// answers.
pub fn take(data_dir: &Path) -> anyhow::Result<Option<File>> {
    // A release build refuses to run in such a session.
    if cfg!(debug_assertions) && std::env::var_os("TREAT_BOOTSTRAP").is_some() {
        return Ok(None);
    }
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("failed to create {}", data_dir.display()))?;
    let path = data_dir.join(NAME);
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => bail!(
            "another shelter-server already serves {}; stop it first",
            data_dir.display()
        ),
        Err(TryLockError::Error(err)) => {
            Err(err).with_context(|| format!("failed to lock {}", path.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_server_has_the_data_directory() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let first = take(&data).unwrap();
        assert!(first.is_some());
        let err = take(&data).unwrap_err().to_string();
        assert!(err.contains("already serves"), "{err}");
        drop(first);
        assert!(take(&data).is_ok());
    }
}
