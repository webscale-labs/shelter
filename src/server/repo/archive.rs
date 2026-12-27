//! Source archives of a commit: its tree as a gzipped tar (`git archive --format=tar.gz`'s
//! layout), for the downloads of a release.
//!
//! Every path sits under one directory, `prefix/`. Files keep their executable bit (mode `0755`,
//! else `0644`), symlinks are symlinks, and submodules are left out, as `git archive` does.
//! Every entry has the committer time of the commit as its mtime, and owner and group 0, so the
//! same commit and prefix always give the same bytes. A path or symlink target longer than the
//! 100 bytes a ustar header holds gets a PAX extended header (`path`, `linkpath`) first.
//!
//! A conflicted commit has no archive: there is no single content to put in it. The files
//! together may hold at most [`MAX_ARCHIVE_INPUT`] bytes, which are checked from the frame
//! headers before anything is decoded. Building runs as a job of the project within
//! [`ARCHIVE_TIMEOUT`].

use std::fmt::Write as _;
use std::time::Duration;

use jj_lib::backend::CommitId;
use jj_lib::backend::TreeValue;
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;

use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::snapshot::Snapshot;

/// Most bytes of file content one archive takes, before compression.
pub const MAX_ARCHIVE_INPUT: u64 = 256 << 20;

/// How long building one archive may take.
pub const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(120);

/// gzip level of archives: zlib's default.
const GZIP_LEVEL: i32 = 6;

/// zlib's window bits for a gzip wrapper: 15 bits of window, plus 16.
const GZIP_WINDOW_BITS: i32 = 16 + 15;

/// Output room for each round of compression.
const GZIP_CHUNK: usize = 64 << 10;

/// Size of a tar block: a header, or a unit of file content, padded with NUL bytes.
const BLOCK: usize = 512;

/// A built archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Archive {
    /// The `.tar.gz` bytes.
    pub bytes: Vec<u8>,
    /// The commit's root directory has a `flake.nix` file, so the archive is a flake.
    pub has_flake: bool,
    /// The commit has submodules, which the archive leaves out.
    pub has_submodules: bool,
}

/// The committer time of `commit` in Unix seconds, which files made from the commit have as their
/// mtime. A time before 1970 is 0.
pub fn commit_mtime(commit: &Commit) -> u64 {
    u64::try_from(commit.committer().timestamp.timestamp.0 / 1000).unwrap_or(0)
}

impl Snapshot {
    /// The tree of `commit` as a `.tar.gz` with every path under `prefix/` (see the module
    /// documentation). A conflicted commit is `409 release_conflicted`; one with more than
    /// [`MAX_ARCHIVE_INPUT`] bytes of files is `409 archive_too_large`.
    pub async fn archive(&self, commit: &CommitId, prefix: &str) -> ApiResult<Archive> {
        let commit = commit.clone();
        let prefix = prefix.to_owned();
        self.job(ARCHIVE_TIMEOUT, move |repo| async move {
            let store = repo.store();
            let commit = store.get_commit_async(&commit).await.map_err(backend_err)?;
            if commit.has_conflict() {
                return Err(ApiError::conflict(
                    "release_conflicted",
                    format!(
                        "{} has conflicts, so it has no single tree to archive",
                        commit.id().hex()
                    ),
                ));
            }
            let backend = ShelterBackend::of(store);
            let mut tar = Tar::new(commit_mtime(&commit));
            let mut input = 0u64;
            let mut has_flake = false;
            let mut has_submodules = false;
            // jj holds the folders around the one it lists.
            job::count_reads(job::Reads::Diff);
            for (path, value) in commit.tree().entries() {
                job::check()?;
                let value = value.map_err(backend_err)?;
                let Some(value) = value.as_resolved() else {
                    return Err(ApiError::internal(format!(
                        "{path:?} is conflicted in a commit without conflicts"
                    )));
                };
                let name = format!("{prefix}/{}", path.as_internal_file_string());
                match value {
                    None => {}
                    Some(TreeValue::GitSubmodule(_)) => has_submodules = true,
                    Some(TreeValue::File { id, executable, .. }) => {
                        input =
                            input.saturating_add(backend.file_size(id).await.map_err(backend_err)?);
                        if input > MAX_ARCHIVE_INPUT {
                            return Err(ApiError::conflict(
                                "archive_too_large",
                                format!(
                                    "the files of {} hold more than {MAX_ARCHIVE_INPUT} bytes",
                                    commit.id().hex()
                                ),
                            ));
                        }
                        has_flake |= path.as_internal_file_string() == "flake.nix";
                        let bytes = backend.read_file_bytes(id).await.map_err(backend_err)?;
                        let mode = if *executable { 0o755 } else { 0o644 };
                        tar.file(&name, mode, &bytes)?;
                    }
                    Some(TreeValue::Symlink(id)) => {
                        let target = store.read_symlink(&path, id).await.map_err(backend_err)?;
                        tar.symlink(&name, &target)?;
                    }
                    Some(TreeValue::Tree(_)) => {
                        return Err(ApiError::internal(format!(
                            "{path:?} is a tree that the entries walk missed"
                        )));
                    }
                }
            }
            Ok(Archive {
                bytes: tar.finish()?,
                has_flake,
                has_submodules,
            })
        })
        .await
    }
}

/// A tar stream written straight into a gzip stream.
struct Tar {
    gzip: Gzip,
    mtime: u64,
}

impl Tar {
    fn new(mtime: u64) -> Self {
        Self {
            gzip: Gzip::new(),
            mtime,
        }
    }

    fn file(&mut self, name: &str, mode: u32, bytes: &[u8]) -> ApiResult<()> {
        self.entry(name, "", mode, b'0', bytes.len() as u64)?;
        self.gzip.write(bytes)?;
        self.pad(bytes.len())
    }

    fn symlink(&mut self, name: &str, target: &str) -> ApiResult<()> {
        self.entry(name, target, 0o777, b'2', 0)
    }

    /// The header of an entry, after a PAX header for a name or link target too long for it.
    fn entry(&mut self, name: &str, link: &str, mode: u32, kind: u8, size: u64) -> ApiResult<()> {
        let mut pax = String::new();
        if name.len() > 100 {
            pax_record(&mut pax, "path", name);
        }
        if link.len() > 100 {
            pax_record(&mut pax, "linkpath", link);
        }
        if !pax.is_empty() {
            let header = self.header("././@PaxHeader", "", 0o644, b'x', pax.len() as u64);
            self.gzip.write(&header)?;
            self.gzip.write(pax.as_bytes())?;
            self.pad(pax.len())?;
        }
        let header = self.header(name, link, mode, kind, size);
        self.gzip.write(&header)
    }

    /// A ustar header; a name or link target over 100 bytes is cut at a character boundary (a
    /// PAX record gives the whole one).
    fn header(&self, name: &str, link: &str, mode: u32, kind: u8, size: u64) -> [u8; BLOCK] {
        let mut header = [0u8; BLOCK];
        let name = cut(name, 100);
        header[..name.len()].copy_from_slice(name.as_bytes());
        octal(&mut header[100..108], u64::from(mode));
        octal(&mut header[108..116], 0);
        octal(&mut header[116..124], 0);
        octal(&mut header[124..136], size);
        octal(&mut header[136..148], self.mtime);
        header[156] = kind;
        let link = cut(link, 100);
        header[157..157 + link.len()].copy_from_slice(link.as_bytes());
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        // The checksum is computed with its own field as spaces.
        header[148..156].fill(b' ');
        let sum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
        octal(&mut header[148..155], u64::from(sum));
        header
    }

    /// Zeros up to the end of the block after `len` bytes of content.
    fn pad(&mut self, len: usize) -> ApiResult<()> {
        let rest = (BLOCK - len % BLOCK) % BLOCK;
        self.gzip.write(&[0; BLOCK][..rest])
    }

    /// The two zero blocks that end a tar, and the end of the gzip stream.
    fn finish(mut self) -> ApiResult<Vec<u8>> {
        self.gzip.write(&[0; 2 * BLOCK])?;
        self.gzip.finish()
    }
}

/// The longest start of `text` of at most `max` bytes that ends at a character boundary.
fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// `value` as zero-padded octal digits filling `field` but its last byte, which stays NUL.
fn octal(field: &mut [u8], value: u64) {
    let digits = field.len() - 1;
    let text = format!("{value:0digits$o}");
    field[..digits].copy_from_slice(&text.as_bytes()[text.len() - digits..]);
    field[digits] = 0;
}

/// Appends the PAX record `<length> <key>=<value>\n`, whose length counts its own digits.
fn pax_record(out: &mut String, key: &str, value: &str) {
    let body = key.len() + value.len() + 3;
    let mut length = body + 1;
    while body + length.to_string().len() != length {
        length = body + length.to_string().len();
    }
    let _ = writeln!(out, "{length} {key}={value}");
}

/// A gzip stream compressed as it is written.
struct Gzip {
    deflate: zlib_rs::Deflate,
    out: Vec<u8>,
}

impl Gzip {
    fn new() -> Self {
        Self {
            deflate: zlib_rs::Deflate::new_with_config(zlib_rs::DeflateConfig {
                level: GZIP_LEVEL,
                window_bits: GZIP_WINDOW_BITS,
                ..zlib_rs::DeflateConfig::default()
            }),
            out: Vec::new(),
        }
    }

    fn write(&mut self, input: &[u8]) -> ApiResult<()> {
        self.compress(input, zlib_rs::DeflateFlush::NoFlush)
    }

    fn finish(mut self) -> ApiResult<Vec<u8>> {
        self.compress(&[], zlib_rs::DeflateFlush::Finish)?;
        Ok(self.out)
    }

    fn compress(&mut self, mut input: &[u8], flush: zlib_rs::DeflateFlush) -> ApiResult<()> {
        loop {
            let start = self.out.len();
            self.out.resize(start + GZIP_CHUNK, 0);
            let (read, written) = (self.deflate.total_in(), self.deflate.total_out());
            let status = self
                .deflate
                .compress(input, &mut self.out[start..], flush)
                .map_err(|err| {
                    ApiError::internal(format!("gzip compression failed: {}", err.as_str()))
                })?;
            let consumed = (self.deflate.total_in() - read) as usize;
            let produced = (self.deflate.total_out() - written) as usize;
            self.out.truncate(start + produced);
            input = &input[consumed..];
            let done = match flush {
                zlib_rs::DeflateFlush::Finish => status == zlib_rs::Status::StreamEnd,
                _ => input.is_empty() && produced < GZIP_CHUNK,
            };
            if done {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pax_records_count_their_own_length() {
        let mut out = String::new();
        pax_record(&mut out, "path", "a");
        assert_eq!(out, "9 path=a\n");
        let mut out = String::new();
        let value = "x".repeat(95);
        pax_record(&mut out, "path", &value);
        assert_eq!(out.len(), 105);
        assert!(out.starts_with("105 path="));
    }

    #[test]
    fn headers_have_valid_checksums() {
        let tar = Tar::new(1_700_000_000);
        let header = tar.header("p/a.txt", "", 0o644, b'0', 3);
        let stored = std::str::from_utf8(&header[148..154]).unwrap();
        let mut blanked = header;
        blanked[148..156].fill(b' ');
        let sum: u32 = blanked.iter().map(|&byte| u32::from(byte)).sum();
        assert_eq!(u32::from_str_radix(stored, 8).unwrap(), sum);
        assert_eq!(&header[124..135], b"00000000003");
        assert_eq!(&header[..7], b"p/a.txt");
    }
}
