//! The checkout of a job's commit, which the server exports and a remote runner extracts.

use std::io::ErrorKind;
use std::path::Path;

use anyhow::ensure;

/// The log of a job for a commit without a flake or Tack entrypoint.
pub const NO_FLAKE: &str = "No flake.nix or Tack entrypoint (.tack/pins.toml with ci.nix or default.nix) at this revision; no packages or checks to run.";

/// Whether the regular file `path` exists. Anything else at `path` is an error.
fn has_file(path: &Path, what: &str) -> anyhow::Result<bool> {
    match path.symlink_metadata() {
        Ok(meta) => {
            ensure!(meta.is_file(), "{what} is not a regular file");
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Whether the checkout `source` has a flake at its root.
pub fn has_flake(source: &Path) -> anyhow::Result<bool> {
    has_file(&source.join("flake.nix"), "The root flake.nix")
}

/// Whether the checkout `source` has something to evaluate at its root: a flake, or `.tack/pins.toml` with
/// `ci.nix` or `default.nix`. Without one, a job has nothing to run and passes with [`NO_FLAKE`].
pub fn has_nix_entrypoint(source: &Path) -> anyhow::Result<bool> {
    if has_flake(source)? {
        return Ok(true);
    }
    let tack = source.join(".tack");
    match tack.symlink_metadata() {
        Ok(meta) => ensure!(meta.is_dir(), "The root .tack entry is not a directory"),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    Ok(has_file(&tack.join("pins.toml"), ".tack/pins.toml")?
        && (has_file(&source.join("ci.nix"), "The root ci.nix")?
            || has_file(&source.join("default.nix"), "The root default.nix")?))
}

/// Gives `path` and everything below it the time `mtime`. A flake can read the newest one of its
/// source (`self.lastModified`), so without this its outputs would depend on when they were
/// evaluated and not only on the commit.
pub fn set_mtimes(path: &Path, mtime: u64) -> std::io::Result<()> {
    if path.symlink_metadata()?.is_dir() {
        for entry in std::fs::read_dir(path)? {
            set_mtimes(&entry?.path(), mtime)?;
        }
    }
    let time = filetime::FileTime::from_unix_time(mtime.cast_signed(), 0);
    filetime::set_symlink_file_times(path, time, time)
}
