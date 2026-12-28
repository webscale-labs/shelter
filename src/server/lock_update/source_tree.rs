//! The files of a commit as Nix fetches them: their NAR hash, computed from a `.tar.gz` without
//! running or unpacking anything, and the flakes among them.

use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::{BufWriter, Read, Write as _};
use std::os::unix::fs::FileExt as _;

use anyhow::{Context as _, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use sha2::{Digest as _, Sha256};
use tar::EntryType;

use crate::server::flake_lock;

/// Maximum uncompressed tar size when computing a NAR hash (512 MiB).
const MAX_UNCOMPRESSED_TAR: usize = 512 << 20;

/// Maximum files/entries in one tarball when computing a NAR hash.
const MAX_NAR_ENTRIES: usize = 200_000;

/// Most folders that an entry of a tarball is in. Hashing it recurses into each.
const MAX_NAR_DEPTH: usize = 512;

/// Most `flake.nix` and `flake.lock` files kept of a tarball, for flakes in folders of it.
const MAX_FLAKE_FILES: usize = 64;

/// Most source trees that are hashed at once. The files of each take up to [`MAX_UNCOMPRESSED_TAR`] of
/// disk, and the names of [`MAX_NAR_ENTRIES`] of them memory.
pub(super) static HASHES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// What a lock file needs of the files of a commit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct FetchedSource {
    pub nar_hash: String,
    /// Its `flake.nix` and `flake.lock` files, by their paths.
    pub flakes: BTreeMap<String, String>,
}

enum NarNode {
    /// Its contents are in the spool of the [`Tree`].
    File {
        executable: bool,
        offset: u64,
        len: u64,
    },
    Symlink(Vec<u8>),
    Directory(BTreeMap<Vec<u8>, NarNode>),
}

impl NarNode {
    fn insert(&mut self, components: &[&[u8]], leaf: NarNode) -> anyhow::Result<()> {
        let Some((&first, rest)) = components.split_first() else {
            return Ok(());
        };
        let NarNode::Directory(entries) = self else {
            bail!("tarball path collides with non-directory entry");
        };
        if rest.is_empty() {
            match (entries.get_mut(first), leaf) {
                (Some(NarNode::Directory(_)), NarNode::Directory(_)) => {}
                (_, node) => {
                    entries.insert(first.to_vec(), node);
                }
            }
            return Ok(());
        }
        let child = entries
            .entry(first.to_vec())
            .or_insert_with(|| NarNode::Directory(BTreeMap::new()));
        child.insert(rest, leaf)
    }
}

/// The files of a tarball without its single top-level directory, as Nix's `fetchTree` unpacks it.
/// A NAR has them in another order, so their contents wait in a file: a source tree can take more
/// memory than there is for it.
pub(super) struct Tree {
    root: NarNode,
    spool: File,
}

impl Tree {
    /// Reads a `.tar.gz` archive. `spool` is an empty file. Blocks.
    pub(super) fn from_tar_gz(compressed: impl Read, spool: File) -> anyhow::Result<Self> {
        Self::from_tar(Gunzip::new(compressed, MAX_UNCOMPRESSED_TAR), spool)
    }

    fn from_tar(tar: impl Read, spool: File) -> anyhow::Result<Self> {
        let mut archive = tar::Archive::new(tar);
        let mut root = NarNode::Directory(BTreeMap::new());
        let mut contents = BufWriter::new(&spool);
        let mut offset = 0;
        let mut count = 0usize;

        for entry in archive.entries().context("invalid tar stream")? {
            let mut entry = entry.context("corrupt tar entry")?;
            let kind = entry.header().entry_type();
            if matches!(
                kind,
                EntryType::XGlobalHeader
                    | EntryType::XHeader
                    | EntryType::GNULongName
                    | EntryType::GNULongLink
            ) {
                continue;
            }
            count += 1;
            ensure!(
                count <= MAX_NAR_ENTRIES,
                "tarball has more than {MAX_NAR_ENTRIES} entries"
            );
            let raw_path = entry.path_bytes().into_owned();
            let parts = strip_top_level_components(&raw_path);
            if parts.is_empty() {
                continue;
            }
            ensure!(
                parts.len() <= MAX_NAR_DEPTH,
                "tarball has folders more than {MAX_NAR_DEPTH} deep"
            );
            match kind {
                EntryType::Directory => {
                    root.insert(&parts, NarNode::Directory(BTreeMap::new()))?;
                }
                EntryType::Regular | EntryType::Continuous => {
                    let executable = entry.header().mode().unwrap_or(0) & 0o111 != 0;
                    let len = std::io::copy(&mut entry, &mut contents)
                        .context("failed reading tar entry")?;
                    let file = NarNode::File {
                        executable,
                        offset,
                        len,
                    };
                    offset += len;
                    root.insert(&parts, file)?;
                }
                EntryType::Symlink => {
                    let target = entry
                        .link_name_bytes()
                        .context("symlink tar entry missing target")?;
                    root.insert(&parts, NarNode::Symlink(target.into_owned()))?;
                }
                _ => {}
            }
        }
        contents.flush()?;
        drop(contents);
        Ok(Self { root, spool })
    }

    /// The hash of the tree with the flakes in it.
    pub(super) fn source(&self) -> anyhow::Result<FetchedSource> {
        Ok(FetchedSource {
            nar_hash: self.nar_hash()?,
            flakes: self.flakes()?,
        })
    }

    /// The canonical SRI hash of the tree's NAR (`sha256-...`).
    pub(super) fn nar_hash(&self) -> anyhow::Result<String> {
        let mut hasher = Sha256::new();
        nar_str(&mut hasher, b"nix-archive-1");
        self.hash(&mut hasher, &self.root)?;
        Ok(format!("sha256-{}", BASE64.encode(hasher.finalize())))
    }

    fn hash(&self, hasher: &mut Sha256, node: &NarNode) -> anyhow::Result<()> {
        nar_str(hasher, b"(");
        nar_str(hasher, b"type");
        match node {
            &NarNode::File {
                executable,
                mut offset,
                len,
            } => {
                nar_str(hasher, b"regular");
                if executable {
                    nar_str(hasher, b"executable");
                    nar_str(hasher, b"");
                }
                nar_str(hasher, b"contents");
                hasher.update(len.to_le_bytes());
                let mut chunk = [0; 16 << 10];
                let end = offset + len;
                while offset < end {
                    let size = chunk.len().min(usize::try_from(end - offset)?);
                    self.spool.read_exact_at(&mut chunk[..size], offset)?;
                    hasher.update(&chunk[..size]);
                    offset += size as u64;
                }
                nar_pad(hasher, len);
            }
            NarNode::Symlink(target) => {
                nar_str(hasher, b"symlink");
                nar_str(hasher, b"target");
                nar_str(hasher, target);
            }
            NarNode::Directory(entries) => {
                nar_str(hasher, b"directory");
                for (name, child) in entries {
                    nar_str(hasher, b"entry");
                    nar_str(hasher, b"(");
                    nar_str(hasher, b"name");
                    nar_str(hasher, name);
                    nar_str(hasher, b"node");
                    self.hash(hasher, child)?;
                    nar_str(hasher, b")");
                }
            }
        }
        nar_str(hasher, b")");
        Ok(())
    }

    /// The `flake.nix` and `flake.lock` files, by their paths.
    fn flakes(&self) -> anyhow::Result<BTreeMap<String, String>> {
        let mut flakes = BTreeMap::new();
        // The ones closest to the root count, so breadth first.
        let mut left = VecDeque::from([(String::new(), &self.root)]);
        while let Some((path, node)) = left.pop_front() {
            match *node {
                NarNode::Directory(ref entries) => {
                    for (name, child) in entries {
                        let Ok(name) = std::str::from_utf8(name) else {
                            continue;
                        };
                        let flake = matches!(name, "flake.nix" | "flake.lock");
                        if flake || matches!(child, NarNode::Directory(_)) {
                            let separator = if path.is_empty() { "" } else { "/" };
                            left.push_back((format!("{path}{separator}{name}"), child));
                        }
                    }
                }
                NarNode::File { offset, len, .. }
                    if len <= flake_lock::MAX_FILE as u64 && flakes.len() < MAX_FLAKE_FILES =>
                {
                    let mut bytes = vec![0; usize::try_from(len)?];
                    self.spool.read_exact_at(&mut bytes, offset)?;
                    if let Ok(text) = String::from_utf8(bytes) {
                        flakes.insert(path, text);
                    }
                }
                NarNode::File { .. } | NarNode::Symlink(_) => {}
            }
        }
        Ok(flakes)
    }
}

/// Decompresses a gzip stream of at most `left` bytes.
struct Gunzip<R> {
    input: R,
    inflate: zlib_rs::Inflate,
    buffer: Vec<u8>,
    /// What is left to decompress of `buffer`.
    unread: std::ops::Range<usize>,
    left: usize,
    ended: bool,
}

impl<R: Read> Gunzip<R> {
    fn new(input: R, limit: usize) -> Self {
        Self {
            input,
            inflate: zlib_rs::Inflate::new(true, 16 + 15),
            buffer: vec![0; 64 << 10],
            unread: 0..0,
            left: limit,
            ended: false,
        }
    }
}

impl<R: Read> Read for Gunzip<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        use std::io::Error;
        while !self.ended && !out.is_empty() {
            let mut at_end = false;
            if self.unread.is_empty() {
                self.unread = 0..self.input.read(&mut self.buffer)?;
                at_end = self.unread.is_empty();
            }
            let before = (self.inflate.total_in(), self.inflate.total_out());
            let input = &self.buffer[self.unread.clone()];
            let status = (self.inflate)
                .decompress(input, out, zlib_rs::InflateFlush::NoFlush)
                .map_err(|err| Error::other(format!("gzip decompression failed: {err:?}")))?;
            self.unread.start += (self.inflate.total_in() - before.0) as usize;
            let produced = (self.inflate.total_out() - before.1) as usize;
            self.ended = status == zlib_rs::Status::StreamEnd;
            self.left = (self.left.checked_sub(produced))
                .ok_or_else(|| Error::other("the decompressed tarball is too large"))?;
            if produced > 0 {
                return Ok(produced);
            }
            if at_end && !self.ended {
                return Err(Error::other("truncated gzip stream"));
            }
        }
        Ok(0)
    }
}

fn strip_top_level_components(raw_path: &[u8]) -> Vec<&[u8]> {
    let parts: Vec<&[u8]> = raw_path
        .split(|&b| b == b'/')
        .filter(|seg| !seg.is_empty() && *seg != b".")
        .collect();
    if parts.len() <= 1 || parts.iter().any(|seg| *seg == b"..") {
        return Vec::new();
    }
    // Skip GitHub's `pax_global_header` if a tar encoder emitted it as a regular file.
    if parts[0] == b"pax_global_header" {
        return Vec::new();
    }
    parts[1..].to_vec()
}

fn nar_str(hasher: &mut Sha256, data: &[u8]) {
    hasher.update((data.len() as u64).to_le_bytes());
    hasher.update(data);
    nar_pad(hasher, data.len() as u64);
}

fn nar_pad(hasher: &mut Sha256, len: u64) {
    hasher.update(&[0u8; 8][..(len.wrapping_neg() % 8) as usize]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(tar: &[u8]) -> anyhow::Result<Tree> {
        Tree::from_tar(tar, tempfile::tempfile().unwrap())
    }

    #[test]
    fn nar_hash_matches_canonical_nix_nar_encoding() {
        let mut tar = tar::Builder::new(Vec::new());
        let mut add_file = |path: &str, mode: u32, data: &[u8]| {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(mode);
            h.set_cksum();
            tar.append_data(&mut h, path, data).unwrap();
        };
        add_file("repo-abc/b.txt", 0o644, b"hello\n");
        add_file("repo-abc/a/run.sh", 0o755, b"#!/bin/sh\n");
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(EntryType::Symlink);
        link.set_size(0);
        link.set_mode(0o777);
        tar.append_link(&mut link, "repo-abc/link", "b.txt")
            .unwrap();
        let tar_bytes = tar.into_inner().unwrap();

        let hash = tree(&tar_bytes).unwrap().nar_hash().unwrap();
        // Exact SRI hash verified with `nix hash path --sri` on the same directory tree.
        assert_eq!(hash, "sha256-39TOmR6tz2lwYeOYF0CMlhcxq/Mh1n88WOhp451g0iA=");
        // Reordering entries in the tar produces the exact same canonical NAR hash.
        let mut tar2 = tar::Builder::new(Vec::new());
        let mut link2 = tar::Header::new_gnu();
        link2.set_entry_type(EntryType::Symlink);
        link2.set_size(0);
        link2.set_mode(0o777);
        tar2.append_link(&mut link2, "different-prefix/link", "b.txt")
            .unwrap();
        let mut h1 = tar::Header::new_gnu();
        h1.set_size(10);
        h1.set_mode(0o755);
        h1.set_cksum();
        tar2.append_data(&mut h1, "different-prefix/a/run.sh", &b"#!/bin/sh\n"[..])
            .unwrap();
        let mut h2 = tar::Header::new_gnu();
        h2.set_size(6);
        h2.set_mode(0o644);
        h2.set_cksum();
        tar2.append_data(&mut h2, "different-prefix/b.txt", &b"hello\n"[..])
            .unwrap();
        let hash2 = tree(&tar2.into_inner().unwrap()).unwrap();
        let hash2 = hash2.nar_hash().unwrap();
        assert_eq!(hash, hash2);
    }

    #[test]
    fn keeps_the_flakes_of_a_tarball_and_refuses_deep_folders() {
        let tar = |paths: &[&str]| {
            let mut tar = tar::Builder::new(Vec::new());
            for path in paths {
                let mut header = tar::Header::new_gnu();
                header.set_size(2);
                header.set_mode(0o644);
                header.set_cksum();
                tar.append_data(&mut header, path, &b"{}"[..]).unwrap();
            }
            tar.into_inner().unwrap()
        };
        let files = ["r/flake.nix", "r/sub/flake.lock", "r/sub/other.nix"];
        let flakes = tree(&tar(&files)).unwrap().flakes().unwrap();
        assert_eq!(
            flakes.keys().collect::<Vec<_>>(),
            ["flake.nix", "sub/flake.lock"]
        );
        let deep = format!("r/{}x", "d/".repeat(MAX_NAR_DEPTH));
        assert!(tree(&tar(&[&deep])).is_err());

        // Compressed, it comes in parts, and may neither end early nor be too large.
        let tar = tar(&files);
        let mut gz = Vec::new();
        let mut deflate = zlib_rs::Deflate::new(1, true, 16 + 15);
        gz.resize(tar.len() + 1024, 0);
        let done = deflate.compress(&tar, &mut gz, zlib_rs::DeflateFlush::Finish);
        assert_eq!(done.unwrap(), zlib_rs::Status::StreamEnd);
        gz.truncate(deflate.total_out() as usize);
        let unpack = |gz: &[u8], limit: usize| {
            Tree::from_tar(Gunzip::new(gz, limit), tempfile::tempfile().unwrap())
        };
        let hash = tree(&tar).unwrap().nar_hash().unwrap();
        let unpacked = unpack(&gz, tar.len()).unwrap();
        assert_eq!(unpacked.nar_hash().unwrap(), hash);
        assert!(unpack(&gz, 600).is_err());
        assert!(unpack(&gz[..40], tar.len()).is_err());
    }
}
