//! Bounded, path-traversal-safe extraction of Shelter commit `.tar.gz` archives.

use std::io::Cursor;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, bail, ensure};

/// Maximum uncompressed tar size accepted from Shelter (128 MiB).
pub const MAX_SOURCE_TAR_BYTES: usize = 128 << 20;

/// Maximum files/entries in a single extracted checkout.
pub const MAX_SOURCE_ENTRIES: usize = 20_000;

/// Decompresses a `.tar.gz` byte buffer with a strict upper bound on output bytes.
pub fn gunzip_bounded(input: &[u8], limit: usize) -> anyhow::Result<Vec<u8>> {
    let mut inflate = zlib_rs::Inflate::new(true, 16 + 15);
    let mut out = Vec::new();
    let mut in_pos = 0usize;
    let mut chunk = vec![0u8; 64 << 10];
    loop {
        let before_in = inflate.total_in();
        let before_out = inflate.total_out();
        let status = inflate
            .decompress(&input[in_pos..], &mut chunk, zlib_rs::InflateFlush::NoFlush)
            .map_err(|err| anyhow::anyhow!("gzip decompression failed: {err:?}"))?;
        let consumed = (inflate.total_in() - before_in) as usize;
        let produced = (inflate.total_out() - before_out) as usize;
        in_pos += consumed;
        ensure!(
            out.len().saturating_add(produced) <= limit,
            "decompressed source archive exceeds {limit} bytes"
        );
        out.extend_from_slice(&chunk[..produced]);
        match status {
            zlib_rs::Status::StreamEnd => return Ok(out),
            zlib_rs::Status::Ok | zlib_rs::Status::BufError => {
                if consumed == 0 && produced == 0 {
                    bail!("truncated gzip stream");
                }
            }
        }
    }
}

/// Safely extracts a Shelter commit `.tar.gz` (whose entries live under `source/...`) into
/// `dest_dir`, preserving executable modes, symlinks, and commit mtimes.
pub fn extract_source_tar_gz(bytes: &[u8], dest_dir: &Path) -> anyhow::Result<()> {
    let tar_bytes = gunzip_bounded(bytes, MAX_SOURCE_TAR_BYTES)?;
    std::fs::create_dir_all(dest_dir)?;
    let mut archive = tar::Archive::new(Cursor::new(tar_bytes));
    let mut count = 0usize;
    let mut common_mtime: Option<u64> = None;

    for entry in archive.entries()? {
        count += 1;
        ensure!(
            count <= MAX_SOURCE_ENTRIES,
            "source archive has more than {MAX_SOURCE_ENTRIES} entries"
        );
        let mut entry = entry?;
        let raw_path = entry.path()?.into_owned();
        let rel = strip_source_prefix(&raw_path)?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        let target = dest_dir.join(&rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mtime = entry.header().mtime().unwrap_or(0);
        common_mtime.get_or_insert(mtime);

        let kind = entry.header().entry_type();
        if kind.is_dir() {
            std::fs::create_dir_all(&target)?;
        } else if kind.is_file() {
            let mode = entry.header().mode().unwrap_or(0o644);
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
                .with_context(|| format!("create {}", target.display()))?;
            std::io::copy(&mut entry, &mut file)?;
            #[cfg(unix)]
            if mode & 0o111 != 0 {
                file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
            }
        } else if kind.is_symlink() {
            #[cfg(unix)]
            {
                let link_target = entry
                    .link_name()?
                    .context("symlink entry missing target")?
                    .into_owned();
                symlink(&link_target, &target)?;
            }
        } else {
            bail!(
                "unsupported tar entry type {kind:?} at {}",
                raw_path.display()
            );
        }
    }

    if let Some(mtime) = common_mtime {
        set_mtimes(dest_dir, mtime)?;
    }
    Ok(())
}

fn strip_source_prefix(raw: &Path) -> anyhow::Result<PathBuf> {
    let mut comps = raw.components();
    let first = comps.next();
    let mut out = PathBuf::new();
    match first {
        Some(Component::Normal(name)) if name == "source" => {}
        Some(Component::Normal(name)) => out.push(name),
        _ => bail!("invalid archive path {}", raw.display()),
    }
    for comp in comps {
        match comp {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => bail!("unsafe archive path {}", raw.display()),
        }
    }
    Ok(out)
}

fn set_mtimes(path: &Path, mtime: u64) -> std::io::Result<()> {
    if path.symlink_metadata()?.is_dir() {
        for entry in std::fs::read_dir(path)? {
            set_mtimes(&entry?.path(), mtime)?;
        }
    }
    let time = filetime::FileTime::from_unix_time(mtime.cast_signed(), 0);
    filetime::set_symlink_file_times(path, time, time)
}

/// Returns true if `source` contains a regular `flake.nix` or a regular `.tack/pins.toml` paired
/// with a regular `ci.nix` or `default.nix`.
pub fn has_nix_entrypoint(source: &Path) -> anyhow::Result<bool> {
    match source.join("flake.nix").symlink_metadata() {
        Ok(meta) => {
            ensure!(meta.is_file(), "The root flake.nix is not a regular file");
            return Ok(true);
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let tack_dir = source.join(".tack");
    match tack_dir.symlink_metadata() {
        Ok(meta) => ensure!(meta.is_dir(), "The root .tack entry is not a directory"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    }
    match tack_dir.join("pins.toml").symlink_metadata() {
        Ok(meta) => ensure!(meta.is_file(), ".tack/pins.toml is not a regular file"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    }
    for name in ["ci.nix", "default.nix"] {
        match source.join(name).symlink_metadata() {
            Ok(meta) => {
                ensure!(meta.is_file(), "The root {name} is not a regular file");
                return Ok(true);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gzip(input: &[u8]) -> Vec<u8> {
        let mut def = zlib_rs::Deflate::new(6, true, 16 + 15);
        let mut out = Vec::new();
        let mut buf = vec![0u8; 4096];
        let mut pos = 0;
        loop {
            let before_in = def.total_in();
            let before_out = def.total_out();
            let flush = if pos >= input.len() {
                zlib_rs::DeflateFlush::Finish
            } else {
                zlib_rs::DeflateFlush::NoFlush
            };
            let status = def.compress(&input[pos..], &mut buf, flush).unwrap();
            pos += (def.total_in() - before_in) as usize;
            let produced = (def.total_out() - before_out) as usize;
            out.extend_from_slice(&buf[..produced]);
            if status == zlib_rs::Status::StreamEnd {
                break;
            }
        }
        out
    }

    #[test]
    fn extracts_valid_source_tar_gz_and_detects_flake() {
        let mut tar = tar::Builder::new(Vec::new());
        let data = b"{ outputs = _: {}; }";
        let mut hdr = tar::Header::new_gnu();
        hdr.set_size(data.len() as u64);
        hdr.set_mode(0o644);
        hdr.set_mtime(1_700_000_000);
        hdr.set_cksum();
        tar.append_data(&mut hdr, "source/flake.nix", &data[..])
            .unwrap();
        let gz = gzip(&tar.into_inner().unwrap());

        let dest = tempfile::tempdir().unwrap();
        extract_source_tar_gz(&gz, dest.path()).unwrap();
        assert!(has_nix_entrypoint(dest.path()).unwrap());
        assert_eq!(
            std::fs::read_to_string(dest.path().join("flake.nix")).unwrap(),
            "{ outputs = _: {}; }"
        );
    }
}
