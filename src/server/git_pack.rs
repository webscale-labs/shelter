//! Git Packfile v2 generation for the read-only Git Smart HTTP adapter
//! ([`super::git_http`]).
//!
//! Shelter stores objects as zstd frames, so every object is decoded and
//! compressed again with zlib. Payloads are read in batches, with nearby
//! frames of a stored pack fetched in one read ([`Project::read_payloads`]).
//!
//! Trees and blobs are sent as Git deltas against the planner's suggested
//! base (the object at the same path in a parent commit) when that at least
//! halves them. The planner guarantees the base is either earlier in the
//! same pack or on the client, so a delta is an `OFS_DELTA` against an
//! earlier entry, or, for clients that accept thin packs, a `REF_DELTA`
//! against an object they have. Delta chains are capped at
//! [`MAX_DELTA_DEPTH`], like `git repack`'s default, so the client's reads
//! stay fast.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use bytes::Bytes;
use sha1::Digest as _;
use shelter_proto::ObjectKind;
use tokio::sync::mpsc;

use crate::server::cache::ByteLru;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::project::Project;

/// Git object type codes in pack entry headers.
const OBJ_COMMIT: u8 = 1;
pub const OBJ_TREE: u8 = 2;
const OBJ_BLOB: u8 = 3;
const OBJ_OFS_DELTA: u8 = 6;
const OBJ_REF_DELTA: u8 = 7;

/// zlib level of pack entries: Git's default. Level 1 made a full clone of a
/// 180-commit repository a third larger (10.0 MiB instead of 7.5) for a
/// fifth less build time, and full clones are cached anyway.
const ZLIB_LEVEL: i32 = 6;

/// Length of the SHA-1 trailer of a pack.
const TRAILER_LEN: u64 = 20;

/// Hand the buffered pack to the response once this much is written.
const CHUNK_SIZE: usize = 256 * 1024;

/// Objects whose payloads are read together.
const READ_BATCH: usize = 1024;

/// Payloads of entries already in the pack kept for use as delta bases.
const RECENT_PAYLOADS: usize = 64 << 20;

/// Longest delta chain in a generated pack (`git repack --depth` default).
const MAX_DELTA_DEPTH: u8 = 50;

/// Objects smaller than this are never sent as deltas.
const MIN_DELTA_SIZE: usize = 64;

/// Objects and bases larger than this are never sent as deltas.
const MAX_DELTA_SIZE: usize = 16 << 20;

/// Bytes of the source hashed per index entry when building a delta.
const DELTA_BLOCK: usize = 16;

/// Largest copy instruction emitted (Git's own encoder uses the same).
const MAX_COPY: usize = 0x10000;

/// One object of a pack, in pack order.
pub struct GitObject {
    pub kind: ObjectKind,
    pub id: Bytes,
    /// Suggested delta base of the same kind, which is earlier in the pack
    /// or on the client.
    pub base: Option<Bytes>,
}

/// What the client accepts.
#[derive(Clone, Copy, Debug)]
pub struct PackOptions {
    /// `OFS_DELTA` entries (`ofs-delta`).
    pub ofs_delta: bool,
    /// Deltas against objects it has that are not in the pack (`thin-pack`).
    pub thin: bool,
}

/// Raw pack bytes, or the error that ended the pack.
pub type PackChunk = Result<Bytes, ApiError>;

pub fn git_type(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Commit => OBJ_COMMIT,
        ObjectKind::Tree => OBJ_TREE,
        ObjectKind::File | ObjectKind::Symlink => OBJ_BLOB,
    }
}

/// Writes the pack of `objects` from a background task. The receiver gets
/// the pack in chunks; a failure ends it with an `Err`.
pub fn spawn_pack(
    project: Arc<Project>,
    objects: Vec<GitObject>,
    options: PackOptions,
) -> mpsc::Receiver<PackChunk> {
    let (tx, rx) = mpsc::channel(4);
    tokio::spawn(async move {
        if let Err(err) = write_pack(&project, &objects, options, &tx).await {
            tracing::error!(project = %project.key, "git pack failed: {err}");
            let _ = tx.send(Err(err)).await;
        }
    });
    rx
}

async fn write_pack(
    project: &Project,
    objects: &[GitObject],
    options: PackOptions,
    tx: &mpsc::Sender<PackChunk>,
) -> ApiResult<()> {
    let count = u32::try_from(objects.len())
        .map_err(|_| ApiError::internal("pack object count exceeds u32::MAX"))?;
    let mut writer = PackWriter::new(count);
    let in_pack: HashSet<(u8, &Bytes)> = objects
        .iter()
        .map(|object| (git_type(object.kind), &object.id))
        .collect();
    let mut placed: HashMap<(u8, Bytes), (u64, u8)> = HashMap::with_capacity(objects.len());
    let recent: ByteLru<(u8, Bytes)> = ByteLru::new(RECENT_PAYLOADS);
    let empty_tree_id = project.empty_tree_id();
    let mut deltas = 0usize;

    for batch in objects.chunks(READ_BATCH) {
        let keys: Vec<_> = batch
            .iter()
            .map(|object| (object.kind, object.id.clone()))
            .collect();
        let payloads = project.read_payloads(&keys).await?;
        for (object, payload) in batch.iter().zip(payloads) {
            let ty = git_type(object.kind);
            let offset = writer.offset();
            let base = object
                .base
                .as_ref()
                .filter(|_| ty != OBJ_COMMIT)
                .filter(|base| **base != empty_tree_id)
                .filter(|_| (MIN_DELTA_SIZE..=MAX_DELTA_SIZE).contains(&payload.len()));
            let delta = match base {
                Some(base_id) => {
                    let bases = DeltaBases {
                        project,
                        placed: &placed,
                        recent: &recent,
                        in_pack: &in_pack,
                        thin: options.thin,
                    };
                    bases.delta(object.kind, base_id, &payload).await?
                }
                None => None,
            };
            let depth = match delta {
                Some(Delta {
                    base_id,
                    base_offset,
                    depth,
                    data,
                }) => {
                    match base_offset {
                        Some(base_offset) if options.ofs_delta => {
                            writer.push_ofs_delta(offset - base_offset, &data)?;
                        }
                        _ => writer.push_ref_delta(base_id, &data)?,
                    }
                    deltas += 1;
                    depth
                }
                None => {
                    writer.push_whole(ty, &payload)?;
                    0
                }
            };
            placed.insert((ty, object.id.clone()), (offset, depth));
            if ty != OBJ_COMMIT {
                recent.insert((ty, object.id.clone()), payload);
            }
            if writer.buffered() >= CHUNK_SIZE && tx.send(Ok(writer.take())).await.is_err() {
                return Ok(()); // client went away
            }
        }
    }
    let size = writer.offset() + TRAILER_LEN;
    let _ = tx.send(Ok(writer.finish())).await;
    tracing::info!(
        project = %project.key,
        objects = objects.len(),
        deltas,
        bytes = size,
        "git pack sent"
    );
    Ok(())
}

/// A Git delta of an object against its suggested base.
struct Delta<'a> {
    base_id: &'a Bytes,
    /// The pack offset of the base, or `None` for a base on the client.
    base_offset: Option<u64>,
    /// The delta-chain depth of the object.
    depth: u8,
    data: Vec<u8>,
}

/// What [`write_pack`] knows about the possible delta bases of the next object.
struct DeltaBases<'a> {
    project: &'a Project,
    /// Pack offset and delta-chain depth of each entry written so far.
    placed: &'a HashMap<(u8, Bytes), (u64, u8)>,
    recent: &'a ByteLru<(u8, Bytes)>,
    in_pack: &'a HashSet<(u8, &'a Bytes)>,
    thin: bool,
}

impl DeltaBases<'_> {
    /// The delta of `payload` against `base_id`, or `None` when the base can't be referenced,
    /// would make the chain too deep, or doesn't at least halve the object.
    async fn delta<'b>(
        &self,
        kind: ObjectKind,
        base_id: &'b Bytes,
        payload: &[u8],
    ) -> ApiResult<Option<Delta<'b>>> {
        let ty = git_type(kind);
        let key = (ty, base_id.clone());
        let (base_offset, depth) = match self.placed.get(&key) {
            Some(&(_, base_depth)) if base_depth >= MAX_DELTA_DEPTH => return Ok(None),
            Some(&(base_offset, base_depth)) => (Some(base_offset), base_depth + 1),
            // A base later in the pack can't be referenced before the client has it; the
            // planner never does this.
            None if self.thin && !self.in_pack.contains(&(ty, base_id)) => (None, 1),
            None => return Ok(None),
        };
        let base_payload = match self.recent.get(&key) {
            Some(payload) => payload,
            None => self.project.read_payload(None, kind, base_id).await?,
        };
        if base_payload.len() > MAX_DELTA_SIZE {
            return Ok(None);
        }
        Ok(
            encode_delta(&base_payload, payload, payload.len() / 2).map(|data| Delta {
                base_id,
                base_offset,
                depth,
                data,
            }),
        )
    }
}

/// Builds a Git Packfile v2, hashing it as it goes.
struct PackWriter {
    buf: Vec<u8>,
    /// Bytes already handed out by [`PackWriter::take`].
    taken: u64,
    hasher: sha1::Sha1,
    deflate: zlib_rs::Deflate,
}

impl PackWriter {
    fn new(count: u32) -> Self {
        let mut buf = Vec::with_capacity(CHUNK_SIZE * 2);
        buf.extend_from_slice(b"PACK");
        buf.extend_from_slice(&2u32.to_be_bytes());
        buf.extend_from_slice(&count.to_be_bytes());
        Self {
            buf,
            taken: 0,
            hasher: sha1::Sha1::new(),
            deflate: zlib_rs::Deflate::new(ZLIB_LEVEL, true, 15),
        }
    }

    /// Offset of the next entry from the start of the pack.
    fn offset(&self) -> u64 {
        self.taken + self.buf.len() as u64
    }

    fn buffered(&self) -> usize {
        self.buf.len()
    }

    fn push_whole(&mut self, ty: u8, payload: &[u8]) -> ApiResult<()> {
        self.push_entry_header(ty, payload.len() as u64);
        self.deflate(payload)
    }

    /// An `OFS_DELTA` entry whose base starts `distance` bytes before it.
    fn push_ofs_delta(&mut self, distance: u64, delta: &[u8]) -> ApiResult<()> {
        self.push_entry_header(OBJ_OFS_DELTA, delta.len() as u64);
        // Big-endian base-128 where each continuation also adds one, so
        // that every value has exactly one encoding.
        let mut encoded = [0u8; 10];
        let mut pos = encoded.len() - 1;
        let mut rest = distance;
        encoded[pos] = (rest & 0x7f) as u8;
        rest >>= 7;
        while rest > 0 {
            rest -= 1;
            pos -= 1;
            encoded[pos] = 0x80 | (rest & 0x7f) as u8;
            rest >>= 7;
        }
        self.buf.extend_from_slice(&encoded[pos..]);
        self.deflate(delta)
    }

    fn push_ref_delta(&mut self, base_id: &[u8], delta: &[u8]) -> ApiResult<()> {
        self.push_entry_header(OBJ_REF_DELTA, delta.len() as u64);
        self.buf.extend_from_slice(base_id);
        self.deflate(delta)
    }

    /// The 3-bit type and the variable-length uncompressed size.
    fn push_entry_header(&mut self, ty: u8, mut size: u64) {
        let mut byte = ((ty & 0x07) << 4) | (size & 0x0f) as u8;
        size >>= 4;
        while size > 0 {
            self.buf.push(byte | 0x80);
            byte = (size & 0x7f) as u8;
            size >>= 7;
        }
        self.buf.push(byte);
    }

    fn deflate(&mut self, data: &[u8]) -> ApiResult<()> {
        self.deflate.reset();
        let start = self.buf.len();
        let bound = zlib_rs::compress_bound(data.len()).max(64);
        self.buf.resize(start + bound, 0);
        let status = self
            .deflate
            .compress(data, &mut self.buf[start..], zlib_rs::DeflateFlush::Finish)
            .map_err(|err| {
                ApiError::internal(format!("zlib compression failed: {}", err.as_str()))
            })?;
        if status != zlib_rs::Status::StreamEnd {
            return Err(ApiError::internal("zlib compression did not finish"));
        }
        self.buf.truncate(start + self.deflate.total_out() as usize);
        Ok(())
    }

    fn take(&mut self) -> Bytes {
        self.hasher.update(&self.buf);
        self.taken += self.buf.len() as u64;
        Bytes::from(std::mem::replace(
            &mut self.buf,
            Vec::with_capacity(CHUNK_SIZE * 2),
        ))
    }

    /// The remaining bytes and the SHA-1 trailer.
    fn finish(mut self) -> Bytes {
        self.hasher.update(&self.buf);
        let trailer = self.hasher.finalize();
        self.buf.extend_from_slice(&trailer);
        Bytes::from(self.buf)
    }
}

/// Encodes `target` as a Git delta against `base`, or `None` if the delta
/// would be longer than `max_len`.
///
/// Every [`DELTA_BLOCK`]-byte block of the base is indexed by hash; the
/// target is scanned byte by byte, and each block match is extended in both
/// directions into one copy instruction. Bytes between copies become insert
/// instructions.
fn encode_delta(base: &[u8], target: &[u8], max_len: usize) -> Option<Vec<u8>> {
    if base.len() < DELTA_BLOCK || target.len() < DELTA_BLOCK {
        return None;
    }
    let blocks = base.len() / DELTA_BLOCK;
    let bits = (usize::BITS - blocks.leading_zeros()).clamp(4, 22);
    let mut table = vec![u32::MAX; 1 << bits];
    // Later blocks overwrite earlier ones with the same hash; any match is
    // verified before use.
    for start in (0..=base.len() - DELTA_BLOCK).step_by(DELTA_BLOCK) {
        table[block_hash(&base[start..], bits)] = start as u32;
    }

    let mut out = Vec::with_capacity(max_len.min(target.len() / 4 + 64));
    push_size(&mut out, base.len());
    push_size(&mut out, target.len());

    let mut pending = 0; // start of the bytes not yet covered by an instruction
    let mut at = 0;
    while at + DELTA_BLOCK <= target.len() {
        let candidate = table[block_hash(&target[at..], bits)];
        if candidate == u32::MAX {
            at += 1;
            continue;
        }
        let candidate = candidate as usize;
        if base[candidate..candidate + DELTA_BLOCK] != target[at..at + DELTA_BLOCK] {
            at += 1;
            continue;
        }
        // Extend backwards into the pending bytes, then forwards.
        let (mut src, mut dst) = (candidate, at);
        while src > 0 && dst > pending && base[src - 1] == target[dst - 1] {
            src -= 1;
            dst -= 1;
        }
        let mut len = at + DELTA_BLOCK - dst;
        while src + len < base.len()
            && dst + len < target.len()
            && base[src + len] == target[dst + len]
        {
            len += 1;
        }
        push_inserts(&mut out, &target[pending..dst]);
        push_copies(&mut out, src, len);
        if out.len() > max_len {
            return None;
        }
        at = dst + len;
        pending = at;
    }
    push_inserts(&mut out, &target[pending..]);
    (out.len() <= max_len).then_some(out)
}

fn block_hash(bytes: &[u8], bits: u32) -> usize {
    let block: [u8; 16] = bytes[..DELTA_BLOCK].try_into().unwrap();
    let value = u128::from_le_bytes(block);
    let mixed = ((value as u64) ^ ((value >> 64) as u64).rotate_left(29))
        .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (mixed >> (64 - bits)) as usize
}

/// Little-endian base-128 size of a delta header.
fn push_size(out: &mut Vec<u8>, mut size: usize) {
    while size >= 0x80 {
        out.push(0x80 | (size & 0x7f) as u8);
        size >>= 7;
    }
    out.push(size as u8);
}

fn push_inserts(out: &mut Vec<u8>, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        let n = bytes.len().min(0x7f);
        out.push(n as u8);
        out.extend_from_slice(&bytes[..n]);
        bytes = &bytes[n..];
    }
}

fn push_copies(out: &mut Vec<u8>, mut offset: usize, mut len: usize) {
    while len > 0 {
        let n = len.min(MAX_COPY);
        let at = out.len();
        out.push(0x80);
        for i in 0..4 {
            let byte = (offset >> (8 * i)) as u8;
            if byte != 0 {
                out[at] |= 1 << i;
                out.push(byte);
            }
        }
        // A size of 0x10000 is encoded as no size bytes.
        if n != MAX_COPY {
            for i in 0..3 {
                let byte = (n >> (8 * i)) as u8;
                if byte != 0 {
                    out[at] |= 0x10 << i;
                    out.push(byte);
                }
            }
        }
        offset += n;
        len -= n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Applies a Git delta (`patch-delta.c`).
    fn apply(base: &[u8], delta: &[u8]) -> Vec<u8> {
        fn size(delta: &[u8], at: &mut usize) -> usize {
            let (mut value, mut shift) = (0usize, 0);
            loop {
                let byte = delta[*at];
                *at += 1;
                value |= usize::from(byte & 0x7f) << shift;
                shift += 7;
                if byte & 0x80 == 0 {
                    return value;
                }
            }
        }
        let mut at = 0;
        assert_eq!(size(delta, &mut at), base.len());
        let target_len = size(delta, &mut at);
        let mut out = Vec::new();
        while at < delta.len() {
            let op = delta[at];
            at += 1;
            if op & 0x80 != 0 {
                let (mut offset, mut len) = (0usize, 0usize);
                for i in 0..4 {
                    if op & (1 << i) != 0 {
                        offset |= usize::from(delta[at]) << (8 * i);
                        at += 1;
                    }
                }
                for i in 0..3 {
                    if op & (0x10 << i) != 0 {
                        len |= usize::from(delta[at]) << (8 * i);
                        at += 1;
                    }
                }
                if len == 0 {
                    len = 0x10000;
                }
                out.extend_from_slice(&base[offset..offset + len]);
            } else {
                assert_ne!(op, 0, "reserved delta opcode");
                out.extend_from_slice(&delta[at..at + usize::from(op)]);
                at += usize::from(op);
            }
        }
        assert_eq!(out.len(), target_len);
        out
    }

    fn text(lines: impl Iterator<Item = String>) -> Vec<u8> {
        lines.collect::<Vec<_>>().join("\n").into_bytes()
    }

    #[test]
    fn deltas_reproduce_the_target() {
        let base = text((0..20_000).map(|n| format!("line {n}")));
        let cases: Vec<Vec<u8>> = vec![
            // Edits in the middle, at both ends, and a moved block.
            text((0..20_000).map(|n| {
                if n == 10_000 {
                    "changed".into()
                } else {
                    format!("line {n}")
                }
            })),
            text(std::iter::once("header".into()).chain((0..20_000).map(|n| format!("line {n}")))),
            text(
                (0..19_000)
                    .map(|n| format!("line {n}"))
                    .chain(std::iter::once("tail".into())),
            ),
            text(
                (15_000..20_000)
                    .chain(0..15_000)
                    .map(|n| format!("line {n}")),
            ),
            // A target that repeats the base, so copies exceed MAX_COPY and
            // offsets need all four bytes of the encoding.
            [&base[..], &base[..], &base[..]].concat(),
        ];
        for target in cases {
            let delta = encode_delta(&base, &target, target.len()).expect("delta fits");
            assert!(
                delta.len() < target.len() / 10,
                "{} vs {}",
                delta.len(),
                target.len()
            );
            assert_eq!(apply(&base, &delta), target);
        }
    }

    #[test]
    fn unrelated_content_is_not_a_delta() {
        let base: Vec<u8> = (0..100_000u32)
            .map(|n| (n.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        let target: Vec<u8> = (0..100_000u32)
            .map(|n| (n.wrapping_mul(40_503) >> 7) as u8)
            .collect();
        assert!(encode_delta(&base, &target, target.len() / 2).is_none());
        // Without a limit it is still a valid delta.
        let delta = encode_delta(&base, &target, usize::MAX).unwrap();
        assert_eq!(apply(&base, &delta), target);
    }
}
