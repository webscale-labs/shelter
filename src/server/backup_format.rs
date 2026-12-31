//! How backups are written: compressed with zstd, and encrypted with a key of their own ([`seal`]). The one of the
//! disk of an app has its used parts with their places ([`pack`]), and that of the database is a tar
//! ([`backup_store`](crate::server::backup_store)).
//!
//! ```text
//! disk   = "SHAB" version:u8 size:u64le piece* end:u64le      end is u64::MAX
//! piece  = offset:u64le length:u32le bytes                    in order, each at most 1 MiB
//! stored = the zstd frame of the data in chunks of 1 MiB, each AES-256-GCM, by the STREAM construction
//! ```
//!
//! STREAM numbers the chunks and marks the last one, so none can be changed, moved, left out or cut off. The host
//! never looks into the file system on the disk.

use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::FileExt as _;
use std::path::Path;

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::KeyInit as _;
use aes_gcm::aead::stream::{DecryptorBE32, EncryptorBE32};
use anyhow::{Context as _, bail, ensure};
use sha2::{Digest as _, Sha256};

const START: &[u8; 5] = b"SHAB\x01";
const END: u64 = u64::MAX;
const PIECE: usize = 1 << 20;
const CHUNK: usize = 1 << 20;
const TAG: usize = 16;
/// The key is used for one backup only, so the nonce needs nothing but the number of the chunk.
const NONCE: [u8; 7] = [0; 7];

pub const KEY_BYTES: usize = 32;

/// Compresses and encrypts what `write` writes, and writes that to `out`. Gives the hash of the data.
pub fn seal(
    key: &[u8; KEY_BYTES],
    out: impl Write,
    write: impl FnOnce(&mut dyn Write) -> anyhow::Result<()>,
) -> anyhow::Result<[u8; 32]> {
    let mut data = Hashed {
        inner: zstd::Encoder::new(Sealed::new(key, out), zstd::DEFAULT_COMPRESSION_LEVEL)?,
        hash: Sha256::new(),
    };
    write(&mut data)?;
    data.inner.finish()?.finish()?;
    Ok(data.hash.finalize().into())
}

/// Gives what [`seal`] wrote to `read`, which has to read all of it. Unless this succeeds, what it got is worthless.
pub fn open<T>(
    key: &[u8; KEY_BYTES],
    stored: impl Read,
    sha256: &[u8],
    read: impl FnOnce(&mut dyn Read) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let mut data = Hashed {
        inner: zstd::Decoder::new(Opened::new(key, stored))?,
        hash: Sha256::new(),
    };
    let opened = read(&mut data)?;
    // Also reads the mark of the last chunk.
    if data.inner.read(&mut [0])? != 0 {
        bail!("something follows its end");
    }
    ensure!(
        data.hash.finalize()[..] == *sha256,
        "it is not the backup that was made"
    );
    Ok(opened)
}

/// Writes the disk `image`, a file of exactly `size` bytes, to `out`. Gives the hash of its data.
pub fn pack(
    image: &Path,
    size: u64,
    key: &[u8; KEY_BYTES],
    out: impl Write,
) -> anyhow::Result<[u8; 32]> {
    let file = File::open(image).with_context(|| format!("open {}", image.display()))?;
    let length = file.metadata()?.len();
    // The machine that has the disk can make the file larger, if it was taken over.
    ensure!(
        length == size,
        "{} has {length} bytes, not {size}",
        image.display()
    );
    seal(key, out, |data| {
        data.write_all(START)?;
        data.write_all(&size.to_le_bytes())?;
        each_piece(&file, size, |offset, piece| {
            let length = u32::try_from(piece.len()).expect("a piece is small");
            data.write_all(&offset.to_le_bytes())?;
            data.write_all(&length.to_le_bytes())?;
            data.write_all(piece)
        })?;
        Ok(data.write_all(&END.to_le_bytes())?)
    })
}

/// Reads what [`pack`] wrote from `stored`, and gives each piece with its place to `put`. Unless this succeeds,
/// what was put is worthless.
pub fn unpack(
    stored: impl Read,
    size: u64,
    key: &[u8; KEY_BYTES],
    sha256: &[u8],
    mut put: impl FnMut(u64, &[u8]) -> io::Result<()>,
) -> anyhow::Result<()> {
    open(key, stored, sha256, |data| {
        let mut start = [0; START.len()];
        data.read_exact(&mut start)?;
        ensure!(start == *START, "it is no backup, or of another version");
        let found = read_u64(data)?;
        ensure!(
            found == size,
            "it is of a disk with {found} bytes, not {size}"
        );
        let mut piece = vec![0; PIECE];
        let mut at = 0;
        loop {
            let offset = read_u64(data)?;
            if offset == END {
                return Ok(());
            }
            let mut length = [0; 4];
            data.read_exact(&mut length)?;
            let length = u32::from_le_bytes(length) as usize;
            let end = offset.checked_add(length as u64);
            let end = end.filter(|end| offset >= at && *end <= size && length <= PIECE);
            at = end.context("a piece has a wrong place")?;
            data.read_exact(&mut piece[..length])?;
            put(offset, &piece[..length])?;
        }
    })
}

fn read_u64(data: &mut dyn Read) -> io::Result<u64> {
    let mut number = [0; 8];
    data.read_exact(&mut number)?;
    Ok(u64::from_le_bytes(number))
}

/// Hashes what goes through.
struct Hashed<T> {
    inner: T,
    hash: Sha256,
}

impl<T: Write> Write for Hashed<T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.hash.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<T: Read> Read for Hashed<T> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(bytes)?;
        self.hash.update(&bytes[..read]);
        Ok(read)
    }
}

/// Encrypts what is written, chunk by chunk.
struct Sealed<W> {
    cipher: EncryptorBE32<Aes256Gcm>,
    chunk: Vec<u8>,
    out: W,
}

impl<W: Write> Sealed<W> {
    fn new(key: &[u8; KEY_BYTES], out: W) -> Self {
        Self {
            cipher: EncryptorBE32::from_aead(Aes256Gcm::new(key.into()), &NONCE.into()),
            chunk: Vec::with_capacity(CHUNK + TAG),
            out,
        }
    }

    /// Writes the last chunk, which can be empty.
    fn finish(mut self) -> io::Result<()> {
        let sealed = self.cipher.encrypt_last_in_place(&[], &mut self.chunk);
        sealed.map_err(|_| io::Error::other("encryption failed"))?;
        self.out.write_all(&self.chunk)?;
        self.out.flush()
    }
}

impl<W: Write> Write for Sealed<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // Only once more follows, as the last one is another kind.
        if self.chunk.len() == CHUNK && !bytes.is_empty() {
            let sealed = self.cipher.encrypt_next_in_place(&[], &mut self.chunk);
            sealed.map_err(|_| io::Error::other("encryption failed"))?;
            self.out.write_all(&self.chunk)?;
            self.chunk.clear();
        }
        let length = bytes.len().min(CHUNK - self.chunk.len());
        self.chunk.extend_from_slice(&bytes[..length]);
        Ok(length)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Decrypts what is read, chunk by chunk. Gives nothing of a chunk that isn't as it was, and no end before the
/// last one.
struct Opened<R> {
    /// `None` after the last chunk.
    cipher: Option<DecryptorBE32<Aes256Gcm>>,
    stored: R,
    /// The next chunk and one more byte, if there is one.
    next: Vec<u8>,
    chunk: Vec<u8>,
    read: usize,
}

impl<R: Read> Opened<R> {
    fn new(key: &[u8; KEY_BYTES], stored: R) -> Self {
        let cipher = DecryptorBE32::from_aead(Aes256Gcm::new(key.into()), &NONCE.into());
        Self {
            cipher: Some(cipher),
            stored,
            next: Vec::new(),
            chunk: Vec::new(),
            read: 0,
        }
    }

    fn open_next(&mut self) -> io::Result<()> {
        const WHOLE: usize = CHUNK + TAG;
        let missing = (WHOLE + 1 - self.next.len()) as u64;
        (&mut self.stored)
            .take(missing)
            .read_to_end(&mut self.next)?;
        let rest = self.next.split_off(self.next.len().min(WHOLE));
        self.chunk = std::mem::replace(&mut self.next, rest);
        self.read = 0;
        let opened = if self.next.is_empty() {
            let cipher = self.cipher.take().expect("the caller looked");
            cipher.decrypt_last_in_place(&[], &mut self.chunk)
        } else {
            let cipher = self.cipher.as_mut().expect("the caller looked");
            cipher.decrypt_next_in_place(&[], &mut self.chunk)
        };
        opened
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "a part was changed or is missing"))
    }
}

impl<R: Read> Read for Opened<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        while self.read == self.chunk.len() {
            if self.cipher.is_none() {
                return Ok(0);
            }
            self.open_next()?;
        }
        let length = bytes.len().min(self.chunk.len() - self.read);
        bytes[..length].copy_from_slice(&self.chunk[self.read..][..length]);
        self.read += length;
        Ok(length)
    }
}

/// Gives each part of `file` up to `size` that isn't a hole to `take`, in pieces of at most [`PIECE`].
pub(super) fn each_piece(
    file: &File,
    size: u64,
    mut take: impl FnMut(u64, &[u8]) -> io::Result<()>,
) -> anyhow::Result<()> {
    let seek = |from: u64, what| {
        let from = i64::try_from(from).expect("a file is smaller");
        // SAFETY: it only moves the position of the file.
        let found = unsafe { libc::lseek(file.as_raw_fd(), from, what) };
        match u64::try_from(found) {
            Ok(found) => Ok(Some(found)),
            Err(_) => match io::Error::last_os_error() {
                // Nothing but a hole is left.
                error if error.raw_os_error() == Some(libc::ENXIO) => Ok(None),
                error => Err(error),
            },
        }
    };
    let mut piece = vec![0; PIECE];
    let mut at = 0;
    while at < size {
        let Some(start) = seek(at, libc::SEEK_DATA)? else {
            break;
        };
        let end = seek(start, libc::SEEK_HOLE)?.unwrap_or(size).min(size);
        at = start;
        while at < end {
            let length = usize::try_from(end - at).unwrap_or(PIECE).min(PIECE);
            file.read_exact_at(&mut piece[..length], at)?;
            take(at, &piece[..length])?;
            at += length as u64;
        }
        at = at.max(start + 1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: u64 = 64 << 20;
    const KEY: [u8; 32] = [7; 32];

    /// A disk with these parts, and bytes that don't compress.
    fn image(parts: &[(u64, usize)]) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(SIZE).unwrap();
        for (offset, length) in parts {
            let mut bytes = vec![0; *length];
            getrandom::fill(&mut bytes).unwrap();
            file.as_file().write_all_at(&bytes, *offset).unwrap();
        }
        file
    }

    fn unpacked(stored: &[u8], key: &[u8; 32], hash: &[u8]) -> anyhow::Result<Vec<u8>> {
        let mut disk = vec![0; SIZE as usize];
        unpack(stored, SIZE, key, hash, |offset, piece| {
            disk[offset as usize..][..piece.len()].copy_from_slice(piece);
            Ok(())
        })?;
        Ok(disk)
    }

    #[test]
    fn a_disk_comes_back_as_it_was() {
        let full: Vec<(u64, usize)> = vec![(0, SIZE as usize)];
        for parts in [
            vec![],
            vec![(0, 5), (3 << 20, (5 << 20) + 123), (SIZE - 10, 10)],
            full,
        ] {
            let image = image(&parts);
            let mut stored = Vec::new();
            let hash = pack(image.path(), SIZE, &KEY, &mut stored).unwrap();
            let disk = std::fs::read(image.path()).unwrap();
            assert!(unpacked(&stored, &KEY, &hash).unwrap() == disk, "{parts:?}");
            // Only what is there takes space, and nobody reads it.
            let used: usize = parts
                .iter()
                .map(|(_, length)| length.next_multiple_of(4096) + 4096)
                .sum();
            assert!(stored.len() < used + (used >> 6) + 1000, "{}", stored.len());
            if let Some((offset, length)) = parts.first() {
                let part = &disk[*offset as usize..][..(*length).min(16)];
                assert!(!stored.windows(part.len()).any(|bytes| bytes == part));
            }
        }
    }

    #[test]
    fn what_was_changed_cut_or_swapped_is_refused() {
        let image = image(&[(0, 5 << 20)]);
        let mut stored = Vec::new();
        let hash = pack(image.path(), SIZE, &KEY, &mut stored).unwrap();
        assert!(unpacked(&stored, &KEY, &hash).is_ok());
        let chunk = CHUNK + TAG;
        assert!(stored.len() > 4 * chunk);
        let mut bad: Vec<(&str, Vec<u8>)> = Vec::new();
        for at in [0, chunk / 2, 2 * chunk + 9, stored.len() - 1] {
            let mut changed = stored.clone();
            changed[at] ^= 1;
            bad.push(("changed", changed));
        }
        for end in [0, 10, chunk, 3 * chunk, stored.len() - 1] {
            bad.push(("cut", stored[..end].to_vec()));
        }
        let mut swapped = stored[chunk..2 * chunk].to_vec();
        swapped.extend(&stored[..chunk]);
        swapped.extend(&stored[2 * chunk..]);
        bad.push(("swapped", swapped));
        bad.push((
            "without one",
            [&stored[..chunk], &stored[2 * chunk..]].concat(),
        ));
        bad.push(("longer", [&stored[..], &[0]].concat()));
        bad.push(("twice", [&stored[..], &stored[..]].concat()));
        for (what, stored) in bad {
            assert!(
                unpacked(&stored, &KEY, &hash).is_err(),
                "{what}, {}",
                stored.len()
            );
        }
        let mut other = KEY;
        other[31] ^= 1;
        assert!(unpacked(&stored, &other, &hash).is_err());
        // Another whole backup with the same key.
        assert!(unpacked(&stored, &KEY, &[0; 32]).is_err());
    }

    #[test]
    fn only_a_disk_of_the_right_size_is_read() {
        let image = image(&[(0, 100)]);
        for size in [SIZE - 4096, SIZE + 4096] {
            let packed = pack(image.path(), size, &KEY, io::sink());
            assert!(packed.is_err(), "{size}");
        }
        let mut stored = Vec::new();
        let hash = pack(image.path(), SIZE, &KEY, &mut stored).unwrap();
        let sink = |_: u64, _: &[u8]| Ok(());
        for size in [SIZE / 2, SIZE * 2] {
            assert!(unpack(&stored[..], size, &KEY, &hash, sink).is_err());
        }
    }
}
