//! Stored pack files: a pack and its index in one immutable Asset, named by
//! the SHA-256 of all its bytes.
//!
//! ```text
//! file   = prefix index pack
//! prefix = "SHSP" version:u8 memory:u24le index_len:u64le    16 bytes, version = 1
//! index  = PackIndex (protobuf)                               index_len bytes
//! pack   = the stored pack in wire format (docs/protocol/specification.md §3)
//! ```
//!
//! Frame offsets in the index are relative to the start of `pack`. Loading a
//! pack's index reads the prefix, and then the index. `memory` tells before that how much memory the
//! index takes ([`index_memory`]): the low 19 bits, shifted left by the upper five. It is zero in
//! packs from before the server wrote it.
//!
//! [`PackBuilder`] writes a pack to a temporary file, as one can be larger than the memory.

use std::fs::File;
use std::io::Write as _;
use std::ops::Range;
use std::os::unix::fs::FileExt as _;
use std::path::Path;

use bytes::Bytes;
use prost::Message as _;
use prost::encoding::{WireType, decode_key, decode_varint};
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt as _;
use tokio::io::AsyncSeekExt as _;

use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::index_memory;
use crate::server::project::PackMeta;
use crate::server::storage::ProjectId;
use crate::server::storage::Storage;

const MAGIC: &[u8; 4] = b"SHSP";
const VERSION: u8 = 1;
const PREFIX_LEN: usize = 16;

/// `PackIndex.version` of the indexes this server writes.
const INDEX_VERSION: u32 = 1;

/// Bits of the number in the `memory` of a prefix, below those of the shift.
const MEMORY_BITS: u32 = 19;

/// Memory for each byte of an index whose prefix doesn't tell it.
const UNKNOWN_MEMORY: u64 = 12;

/// Bytes of an index that is copied when it is read.
const SMALL_INDEX: u64 = 1 << 20;

/// Bytes of a pack that a [`PackBuilder`] keeps in memory before it writes them.
const WRITE_SIZE: usize = 1 << 20;

/// An encoded pack file, whose ID is known once it is stored ([`Storage::put_pack`]).
pub struct PackFile {
    head: Bytes,
    pack: File,
    pack_size: u64,
    memory: u64,
}

impl PackFile {
    #[cfg(test)]
    pub fn new(index: &pb::PackIndex, pack: &[u8]) -> Self {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(pack).unwrap();
        let (head, memory) = encode_head(index);
        Self {
            head,
            pack: file,
            pack_size: pack.len() as u64,
            memory,
        }
    }

    /// Bytes of the whole file.
    pub fn size(&self) -> u64 {
        self.head.len() as u64 + self.pack_size
    }

    /// The bytes of the file.
    pub async fn reader(&self) -> ApiResult<impl AsyncRead + Unpin> {
        let mut pack = tokio::fs::File::from_std(self.pack.try_clone()?);
        pack.rewind().await?;
        Ok((&self.head[..]).chain(pack))
    }

    /// What the server keeps of the file once it is stored as `id`.
    pub fn meta(&self, id: String) -> PackMeta {
        PackMeta {
            id,
            size: self.pack_size,
            data_offset: self.head.len() as u64,
            memory: self.memory,
        }
    }
}

/// The prefix and the index, and the memory that the prefix tells.
fn encode_head(index: &pb::PackIndex) -> (Bytes, u64) {
    let index_len = index.encoded_len();
    let memory = encode_memory(index_memory::of_index(index));
    let mut head = Vec::with_capacity(PREFIX_LEN + index_len);
    head.extend_from_slice(MAGIC);
    head.push(VERSION);
    head.extend_from_slice(&memory);
    head.extend_from_slice(&(index_len as u64).to_le_bytes());
    index
        .encode(&mut head)
        .expect("a Vec grows to fit the index");
    (head.into(), decode_memory(memory))
}

/// `bytes`, rounded up to what fits the prefix.
fn encode_memory(bytes: u64) -> [u8; 3] {
    let bits = u64::BITS - bytes.leading_zeros();
    // One bit is left for the rounding.
    let shift = bits.saturating_sub(MEMORY_BITS - 1);
    let [memory @ .., _] = (shift << MEMORY_BITS | bytes.div_ceil(1 << shift) as u32).to_le_bytes();
    memory
}

fn decode_memory([a, b, c]: [u8; 3]) -> u64 {
    let memory = u32::from_le_bytes([a, b, c, 0]);
    u64::from(memory & ((1 << MEMORY_BITS) - 1)) << (memory >> MEMORY_BITS)
}

/// Writes a stored pack to a temporary file without a name, which goes away with the builder. Its
/// methods write to the disk, so they are for blocking threads.
pub struct PackBuilder {
    file: File,
    writer: PackWriter,
    /// Bytes of the pack in `file`; the rest is in `writer`.
    written: u64,
}

impl PackBuilder {
    /// A builder whose file is in `dir`, which is [`Storage::local_dir`].
    pub fn new(dir: &Path) -> ApiResult<Self> {
        Ok(Self {
            file: tempfile::tempfile_in(dir)?,
            writer: PackWriter::new(),
            written: 0,
        })
    }

    /// Bytes of the pack so far: where the next frame starts.
    pub fn len(&self) -> u64 {
        self.written + self.writer.buffered_len() as u64
    }

    /// Appends the encoded `frame`, and gives where it starts in the pack.
    pub fn push_frame(&mut self, frame: &[u8]) -> ApiResult<u64> {
        self.push_part(frame, true)
    }

    /// Appends the next bytes of a frame; `last` ends it. Gives where they start in the pack.
    pub fn push_part(&mut self, bytes: &[u8], last: bool) -> ApiResult<u64> {
        let start = self.len();
        self.writer.push_frame_part(bytes, last);
        if self.writer.buffered_len() >= WRITE_SIZE {
            self.write_out()?;
        }
        Ok(start)
    }

    fn write_out(&mut self) -> ApiResult<()> {
        let bytes = self.writer.take_buffered();
        self.file.write_all(&bytes)?;
        self.written += bytes.len() as u64;
        Ok(())
    }

    /// Reads bytes of the pack so far.
    pub fn read(&mut self, range: Range<u64>) -> ApiResult<Vec<u8>> {
        if range.end > self.written {
            self.write_out()?;
        }
        let mut bytes = vec![0; (range.end - range.start) as usize];
        self.file.read_exact_at(&mut bytes, range.start)?;
        Ok(bytes)
    }

    /// The pack file with the index `entries` and `commits`, and that index.
    pub fn finish(
        mut self,
        mut entries: Vec<pb::PackIndexEntry>,
        commits: Vec<pb::IndexedCommit>,
    ) -> ApiResult<(PackFile, pb::PackIndex)> {
        let (rest, _) = self.writer.finish();
        self.file.write_all(&rest)?;
        let pack_size = self.written + rest.len() as u64;
        // No two are of the same object.
        entries.sort_unstable_by(|a, b| (a.kind, &a.id).cmp(&(b.kind, &b.id)));
        let index = pb::PackIndex {
            version: INDEX_VERSION,
            pack_size,
            entries,
            commits,
        };
        let (head, memory) = encode_head(&index);
        let file = PackFile {
            head,
            pack: self.file,
            pack_size,
            memory,
        };
        Ok((file, index))
    }
}

/// What the prefix of a pack file tells.
#[derive(Clone, Copy)]
struct Prefix {
    /// Length of the prefix plus the index.
    head_len: u64,
    /// [`PackMeta::memory`].
    memory: u64,
}

/// Reads the prefix of a file of `file_size` bytes.
fn read_prefix(pack_id: &str, bytes: &[u8], file_size: u64) -> ApiResult<Prefix> {
    let corrupt = |what: &str| ApiError::internal(format!("pack file {pack_id} {what}"));
    let truncated = || corrupt("is truncated");
    let prefix = bytes.get(..PREFIX_LEN).ok_or_else(truncated)?;
    if &prefix[..4] != MAGIC {
        return Err(corrupt("has a bad magic number"));
    }
    if prefix[4] != VERSION {
        return Err(corrupt(&format!("has unknown version {}", prefix[4])));
    }
    let index_len = u64::from_le_bytes(prefix[8..16].try_into().unwrap());
    let head_len = index_len
        .checked_add(PREFIX_LEN as u64)
        .ok_or_else(|| corrupt("has a bad index length"))?;
    if head_len > file_size {
        return Err(truncated());
    }
    let memory = match decode_memory([prefix[5], prefix[6], prefix[7]]) {
        0 => index_len.saturating_mul(UNKNOWN_MEMORY),
        memory => memory,
    };
    Ok(Prefix { head_len, memory })
}

fn check_size(pack_id: &str, head_len: u64, pack_size: u64, file_size: u64) -> ApiResult<()> {
    if head_len.checked_add(pack_size) == Some(file_size) {
        return Ok(());
    }
    Err(ApiError::internal(format!(
        "pack file {pack_id} is {file_size} bytes; its index expects {}",
        head_len.saturating_add(pack_size)
    )))
}

/// The prefix of a pack file, which tells how much memory its index takes. Nothing else of a pack is
/// read before there is room for that.
pub struct IndexHead {
    pack_id: String,
    prefix: Prefix,
    file_size: u64,
}

impl IndexHead {
    /// `None` if the project has no such pack file.
    pub async fn open(
        storage: &Storage,
        project: ProjectId,
        pack_id: &str,
    ) -> ApiResult<Option<Self>> {
        let first = storage
            .read_pack(project, pack_id, Some(0..PREFIX_LEN as u64))
            .await?;
        let Some((first, file_size)) = first else {
            return Ok(None);
        };
        let prefix = read_prefix(pack_id, &first, file_size)?;
        Ok(Some(Self {
            pack_id: pack_id.to_owned(),
            prefix,
            file_size,
        }))
    }

    pub fn pack_id(&self) -> &str {
        &self.pack_id
    }

    /// [`PackMeta::memory`].
    pub fn memory(&self) -> u64 {
        self.prefix.memory
    }

    /// Reads the index, without the pack data. `None` if the pack file is gone.
    pub async fn read(
        self,
        storage: &Storage,
        project: ProjectId,
    ) -> ApiResult<Option<StoredIndex>> {
        let head_len = self.prefix.head_len;
        let head = storage.read_pack(project, &self.pack_id, Some(0..head_len));
        let Some((head, _)) = head.await? else {
            return Ok(None);
        };
        // What is read of an index keeps its bytes, and a small read can be part of a larger buffer.
        let head = match head_len <= SMALL_INDEX {
            true => Bytes::copy_from_slice(&head),
            false => head,
        };
        StoredIndex::new(self.pack_id, self.prefix, head, self.file_size).map(Some)
    }
}

/// The index of a pack file, still encoded. What is decoded of it shares its bytes.
pub struct StoredIndex {
    pub meta: PackMeta,
    index: Bytes,
}

/// An entry of a pack index.
#[expect(
    clippy::large_enum_variant,
    reason = "there is one at a time, so a box would only cost an allocation for each commit"
)]
pub enum IndexPart {
    Object(pb::PackIndexEntry),
    Commit(Bytes, pb::Commit),
}

impl StoredIndex {
    /// `head` is the prefix and the index of the file.
    fn new(pack_id: String, prefix: Prefix, head: Bytes, file_size: u64) -> ApiResult<Self> {
        let index = head.slice(PREFIX_LEN..);
        // The numbers come first.
        let (mut rest, mut pack_size) = (index.clone(), 0);
        while !rest.is_empty() {
            let (tag, WireType::Varint) = decode_key(&mut rest).map_err(ApiError::internal)? else {
                break;
            };
            let value = decode_varint(&mut rest).map_err(ApiError::internal)?;
            if tag == 2 {
                pack_size = value;
            }
        }
        check_size(&pack_id, head.len() as u64, pack_size, file_size)?;
        let meta = PackMeta {
            id: pack_id,
            size: pack_size,
            data_offset: head.len() as u64,
            memory: prefix.memory,
        };
        Ok(Self { meta, index })
    }

    /// Decodes the whole index at once.
    pub fn decode(self) -> ApiResult<(PackMeta, pb::PackIndex)> {
        let index = pb::PackIndex::decode(self.index).map_err(ApiError::internal)?;
        Ok((self.meta, index))
    }

    /// Decodes the entries one by one, as all of them take far more memory than what is made of
    /// them.
    pub fn parts(self) -> (PackMeta, impl Iterator<Item = ApiResult<IndexPart>>) {
        let mut rest = self.index;
        let parts = std::iter::from_fn(move || next_part(&mut rest).transpose());
        (self.meta, parts)
    }
}

/// Decodes the next entry of a [`pb::PackIndex`], or gives `None` at its end.
fn next_part(rest: &mut Bytes) -> ApiResult<Option<IndexPart>> {
    while !rest.is_empty() {
        let (tag, wire) = decode_key(rest).map_err(ApiError::internal)?;
        let value = decode_varint(rest).map_err(ApiError::internal)?;
        if wire != WireType::LengthDelimited {
            continue;
        }
        let end = usize::try_from(value).ok().filter(|end| *end <= rest.len());
        let end = end.ok_or_else(|| ApiError::internal("an entry of a pack index is cut off"))?;
        let part = rest.split_to(end);
        match tag {
            3 => {
                let entry = pb::PackIndexEntry::decode(part).map_err(ApiError::internal)?;
                return Ok(Some(IndexPart::Object(entry)));
            }
            4 => {
                let part = pb::IndexedCommit::decode(part).map_err(ApiError::internal)?;
                let mut commit = part.commit.unwrap_or_default();
                // Lists grow by doubling, and a server keeps many commits.
                commit.parents.shrink_to_fit();
                commit.root_tree.shrink_to_fit();
                commit.extra_trees.shrink_to_fit();
                commit.conflict_labels.shrink_to_fit();
                return Ok(Some(IndexPart::Commit(part.id, commit)));
            }
            _ => {}
        }
    }
    Ok(None)
}

/// Reads a pack's index without its pack data. `None` if the project has
/// no such pack file.
#[cfg(test)]
pub async fn read_index(
    storage: &Storage,
    project: ProjectId,
    pack_id: &str,
) -> ApiResult<Option<(PackMeta, pb::PackIndex)>> {
    let Some(head) = IndexHead::open(storage, project, pack_id).await? else {
        return Ok(None);
    };
    let index = head.read(storage, project).await?;
    index.map(StoredIndex::decode).transpose()
}

/// Splits a whole pack file into its index and its pack.
pub fn split(pack_id: &str, file: Bytes) -> ApiResult<(pb::PackIndex, Bytes)> {
    let file_size = file.len() as u64;
    let prefix = read_prefix(pack_id, &file, file_size)?;
    let head_len = prefix.head_len as usize;
    // A copy, as the index keeps its bytes.
    let head = Bytes::copy_from_slice(&file[..head_len]);
    let index = StoredIndex::new(pack_id.to_owned(), prefix, head, file_size)?;
    Ok((index.decode()?.1, file.slice(head_len..)))
}

#[cfg(test)]
mod tests {
    use sha2::Digest as _;

    use super::*;
    use crate::tests::TestStore;
    use crate::tests::temp_project;

    fn index_with_commits(count: usize) -> pb::PackIndex {
        pb::PackIndex {
            version: 1,
            pack_size: 5,
            entries: vec![],
            commits: (0..count)
                .map(|i| pb::IndexedCommit {
                    id: Bytes::from(vec![i as u8; 20]),
                    commit: Some(pb::Commit {
                        description: "x".repeat(100),
                        ..Default::default()
                    }),
                })
                .collect(),
        }
    }

    #[test]
    fn a_prefix_tells_the_memory_rounded_up() {
        for bytes in [
            0,
            1,
            (1 << 18) - 1,
            1 << 18,
            (1 << 18) + 1,
            5_000_000_001,
            (1 << 40) - 1,
        ] {
            let told = decode_memory(encode_memory(bytes));
            assert!(
                (bytes..=bytes + (bytes >> 17)).contains(&told),
                "{bytes}: {told}"
            );
        }
    }

    #[tokio::test]
    async fn indexes_are_read_back() {
        let store = TestStore::new().await;
        let storage = &store.storage;
        let project = temp_project(storage, "alice/tools").await;
        for commits in [1, 2000] {
            let index = index_with_commits(commits);
            let file = PackFile::new(&index, b"SHPK!");
            let stored = storage.put_pack(project, &file, None).await.unwrap();

            let (meta, read) = read_index(storage, project, &stored.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(read, index);
            assert_eq!(meta.data_offset, file.head.len() as u64);
            assert_eq!(meta.size, 5);
            assert_eq!(meta.memory, file.memory);

            let (whole, size) = storage
                .read_pack(project, &stored.id, None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(size, whole.len() as u64);
            assert_eq!(hex::encode(sha2::Sha256::digest(&whole)), stored.id);
            let (split_index, pack) = split(&stored.id, whole).unwrap();
            assert_eq!(split_index, index);
            assert_eq!(&pack[..], b"SHPK!");
        }
        assert!(
            read_index(storage, project, &"0".repeat(64))
                .await
                .unwrap()
                .is_none()
        );
    }
}
