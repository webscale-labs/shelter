//! Reading and writing Shelter's TOML state and configuration files.

use std::fs;
use std::io::ErrorKind;
use std::io::Write as _;
use std::path::Path;

use anyhow::Context as _;
use serde::de::DeserializeOwned;

/// The text of `path`, or `None` if it doesn't exist.
pub fn read_if_exists(path: &Path) -> anyhow::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
    }
}

pub fn parse_toml<T: DeserializeOwned>(path: &Path, text: &str) -> anyhow::Result<T> {
    toml::from_str(text).with_context(|| format!("failed to parse {}", path.display()))
}

/// The TOML file at `path`, or the default value if it doesn't exist.
pub fn read_toml_or_default<T: DeserializeOwned + Default>(path: &Path) -> anyhow::Result<T> {
    match read_if_exists(path)? {
        Some(text) => parse_toml(path, &text),
        None => Ok(T::default()),
    }
}

pub fn remove_if_exists(path: &Path) -> anyhow::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            Err(err).with_context(|| format!("failed to remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Writes `contents` to `path` atomically (temporary file + rename), creating
/// the parent directory.
pub fn write_atomic(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let dir = path.parent().context("path has no parent directory")?;
    fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    write_atomic_with(
        path,
        contents,
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true),
    )
}

/// [`write_atomic`] into an existing directory, opening the temporary file
/// with `options` (which set its permissions).
pub fn write_atomic_with(
    path: &Path,
    contents: &[u8],
    options: &fs::OpenOptions,
) -> anyhow::Result<()> {
    let tmp = path.with_file_name(format!(
        ".{}.tmp{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let result = (|| -> std::io::Result<()> {
        let mut file = options.open(&tmp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        fs::remove_file(&tmp).ok();
    }
    result.with_context(|| format!("failed to write {}", path.display()))
}
