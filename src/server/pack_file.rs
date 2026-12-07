//! Stored pack files: a pack and its index in one immutable Asset, named by
//! the SHA-256 of all its bytes.
//!
//! ```text
//! file   = prefix index pack
//! prefix = "SHSP" version:u8 reserved:u24 index_len:u64le    16 bytes, version = 1
//! index  = PackIndex (protobuf)                               index_len bytes
//! pack   = the stored pack in wire format (docs/protocol/specification.md §3)
//! ```
//!
//! Frame offsets in the index are relative to the start of `pack`. Loading a
//! pack's index reads the first [`INDEX_READ_SIZE`] bytes of the file, plus
//! one more ranged read if the index doesn't fit.

use bytes::Bytes;
use prost::Message as _;
use sha2::Digest as _;
use shelter_proto::pb;

use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::project::PackMeta;
use crate::server::storage::ProjectId;
use crate::server::storage::Storage;

const MAGIC: &[u8; 4] = b"SHSP";
const VERSION: u8 = 1;
const PREFIX_LEN: usize = 16;

/// `PackIndex.version` of the indexes this server writes.
const INDEX_VERSION: u32 = 1;

/// Bytes read to load an index. Covers the prefix and index of most packs.
pub const INDEX_READ_SIZE: u64 = 64 << 10;

/// An encoded pack file.
pub struct PackFile {
    /// Lower-case hex SHA-256 of the whole file: the pack ID.
    pub id: String,
    pub head: Bytes,
    pub pack: Bytes,
}

impl PackFile {
    /// The pack file of the stored pack `pack` with the index `entries` and `commits`, and that
    /// index.
    pub fn build(
        mut entries: Vec<pb::PackIndexEntry>,
        commits: Vec<pb::IndexedCommit>,
        pack: Vec<u8>,
    ) -> (Self, pb::PackIndex) {
        entries.sort_by(|a, b| (a.kind, &a.id).cmp(&(b.kind, &b.id)));
        let index = pb::PackIndex {
            version: INDEX_VERSION,
            pack_size: pack.len() as u64,
            entries,
            commits,
        };
        (Self::new(&index, Bytes::from(pack)), index)
    }

    pub fn new(index: &pb::PackIndex, pack: Bytes) -> Self {
        let index_len = index.encoded_len();
        let mut head = Vec::with_capacity(PREFIX_LEN + index_len);
        head.extend_from_slice(MAGIC);
        head.extend_from_slice(&[VERSION, 0, 0, 0]);
        head.extend_from_slice(&(index_len as u64).to_le_bytes());
        index
            .encode(&mut head)
            .expect("a Vec grows to fit the index");
        let digest = sha2::Sha256::new()
            .chain_update(&head)
            .chain_update(&pack)
            .finalize();
        Self {
            id: hex::encode(digest),
            head: Bytes::from(head),
            pack,
        }
    }

    pub fn meta(&self) -> PackMeta {
        PackMeta {
            id: self.id.clone(),
            size: self.pack.len() as u64,
            data_offset: self.head.len() as u64,
        }
    }
}

/// Length of the prefix plus the index, read from the prefix of a file of `file_size` bytes.
fn head_len(pack_id: &str, bytes: &[u8], file_size: u64) -> ApiResult<u64> {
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
    Ok(head_len)
}

/// Decodes the index from the file's head and checks the file size.
fn decode_index(
    pack_id: &str,
    head: &[u8],
    file_size: u64,
) -> ApiResult<(PackMeta, pb::PackIndex)> {
    let index = pb::PackIndex::decode(&head[PREFIX_LEN..]).map_err(ApiError::internal)?;
    let data_offset = head.len() as u64;
    if data_offset.checked_add(index.pack_size) != Some(file_size) {
        return Err(ApiError::internal(format!(
            "pack file {pack_id} is {file_size} bytes; its index expects {}",
            data_offset.saturating_add(index.pack_size)
        )));
    }
    let meta = PackMeta {
        id: pack_id.to_owned(),
        size: index.pack_size,
        data_offset,
    };
    Ok((meta, index))
}

/// Reads a pack's index without its pack data. `None` if the project has
/// no such pack file.
pub async fn read_index(
    storage: &Storage,
    project: ProjectId,
    pack_id: &str,
) -> ApiResult<Option<(PackMeta, pb::PackIndex)>> {
    let Some((first, file_size)) = storage
        .read_pack(project, pack_id, Some(0..INDEX_READ_SIZE))
        .await?
    else {
        return Ok(None);
    };
    let head_len = head_len(pack_id, &first, file_size)?;
    let head = if head_len <= first.len() as u64 {
        first.slice(..head_len as usize)
    } else {
        let Some((rest, _)) = storage
            .read_pack(project, pack_id, Some(first.len() as u64..head_len))
            .await?
        else {
            return Ok(None);
        };
        Bytes::from([first, rest].concat())
    };
    decode_index(pack_id, &head, file_size).map(Some)
}

/// Splits a whole pack file into its index and its pack.
pub fn split(pack_id: &str, file: Bytes) -> ApiResult<(pb::PackIndex, Bytes)> {
    let head_len = head_len(pack_id, &file, file.len() as u64)? as usize;
    let (_, index) = decode_index(pack_id, &file[..head_len], file.len() as u64)?;
    Ok((index, file.slice(head_len..)))
}

#[cfg(test)]
mod tests {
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

    #[tokio::test]
    async fn index_reads_with_one_or_two_ranges() {
        let store = TestStore::new().await;
        let storage = &store.storage;
        let project = temp_project(storage, "alice/tools").await;
        // A small index fits the first read; a large one needs a second.
        for commits in [1, 2000] {
            let index = index_with_commits(commits);
            let file = PackFile::new(&index, Bytes::from_static(b"SHPK!"));
            assert_eq!(
                file.head.len() as u64 > INDEX_READ_SIZE,
                commits > 1,
                "test sizes"
            );
            storage.put_pack(project, &file).await.unwrap();

            let (meta, read) = read_index(storage, project, &file.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(read, index);
            assert_eq!(meta.data_offset, file.head.len() as u64);
            assert_eq!(meta.size, 5);

            let (whole, size) = storage
                .read_pack(project, &file.id, None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(size, whole.len() as u64);
            assert_eq!(hex::encode(sha2::Sha256::digest(&whole)), file.id);
            let (split_index, pack) = split(&file.id, whole).unwrap();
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
