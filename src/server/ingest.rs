//! `POST .../packs`: receiving, validating and storing an uploaded pack.
//!
//! This is the only place where the server compresses anything. Every
//! frame is fully decoded on the way in, and every payload must be the Git
//! object hashing to the frame's ID (all kinds, commits included); commits
//! and trees must also decode, so corrupt compression, bad delta bases and
//! malformed or mislabelled objects are rejected before anything is
//! written. This holds for frames of objects the server already has, too,
//! so an accepted upload contains no invalid frame. The upload is then
//! re-framed into a *stored pack* where
//!
//! * every new object gets a self-contained **full frame** (raw or zstd):
//!   frames uploaded that way are kept byte for byte, and objects uploaded
//!   as deltas are zstd-compressed once, here;
//! * uploaded **delta frames are kept too**, next to the full frame, so
//!   fetches can forward them verbatim to receivers that have the base;
//! * objects the server already publishes, and duplicates, are dropped.
//!
//! Delta bases may be earlier objects of the upload, published objects, or
//! objects of earlier uploads named with `?base=` (so a large push can be
//! split into several packs). Stored packs never depend on other packs.
//! Uploading a pack does not publish it: that is what `push` does.

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use shelter_proto::ObjectKind;
use shelter_proto::git;
use shelter_proto::ids::short_hex;
use shelter_proto::pack;
use shelter_proto::pack::Frame;
use shelter_proto::pack::PackReader;
use shelter_proto::pack::PackWriter;
use shelter_proto::pack::parse_single_frame;
use shelter_proto::pb;

use crate::server::cache::ByteLru;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::pack_file::PackFile;
use crate::server::project::ObjKey;
use crate::server::project::Overlay;
use crate::server::project::PackMeta;
use crate::server::project::Project;

struct LocalObject {
    /// Location of the frame in the *uploaded* pack.
    offset: usize,
    len: usize,
}

struct Ingest<'a> {
    project: &'a Project,
    body: &'a [u8],
    /// Earlier uploads named as delta-base sources.
    bases: &'a Overlay,
    /// `None` = object already published on the server (not stored again).
    local: HashMap<ObjKey, Option<LocalObject>>,
    decoded: ByteLru<ObjKey>,
}

impl Ingest<'_> {
    /// Returns the payload of a delta base: an earlier object in the
    /// upload, a published object, or an object of a `?base=` pack.
    async fn base_payload(&self, kind: ObjectKind, base_id: &[u8]) -> ApiResult<Bytes> {
        let mut key: ObjKey = (kind, Bytes::copy_from_slice(base_id));
        // The deltas between the wanted object and the first base at hand, which the upload may
        // chain without a limit.
        let mut deltas = Vec::new();
        let mut payload = loop {
            if let Some(payload) = self.decoded.get(&key) {
                break payload;
            }
            let Some(Some(local)) = self.local.get(&key) else {
                if !self.project.has_object_in(Some(self.bases), kind, &key.1) {
                    return Err(ApiError::bad_request(
                        "missing_delta_base",
                        format!("delta base {kind} {} not found", short_hex(&key.1)),
                    ));
                }
                break self
                    .project
                    .read_payload(Some(self.bases), kind, &key.1)
                    .await?;
            };
            // Evicted from the cache: decode it again from the upload.
            let frame = parse_single_frame(&self.body[local.offset..local.offset + local.len])?;
            let Some(base_id) = frame.base else {
                break self.decode(key, &frame, None)?;
            };
            let base = (kind, Bytes::copy_from_slice(base_id));
            deltas.push((std::mem::replace(&mut key, base), frame));
        };
        for (key, frame) in deltas.into_iter().rev() {
            payload = self.decode(key, &frame, Some(&payload[..]))?;
        }
        Ok(payload)
    }

    /// Decodes the frame of the object `key` of the upload, and keeps the payload.
    fn decode(&self, key: ObjKey, frame: &Frame<'_>, base: Option<&[u8]>) -> ApiResult<Bytes> {
        let payload = Bytes::from(frame.decode(base, self.project.limits().max_object_size)?);
        self.decoded.insert(key, payload.clone());
        Ok(payload)
    }
}

/// Checks that `payload` is the Git object `frame.id` and decodes commits.
fn validate_payload(
    project: &Project,
    frame: &Frame<'_>,
    payload: &[u8],
) -> ApiResult<Option<pb::Commit>> {
    let format = project.format();
    let id_len = format.object_id_length as usize;
    let bad = |message: String| {
        ApiError::bad_request(
            "bad_object",
            format!("{} {}: {message}", frame.kind, short_hex(frame.id)),
        )
    };
    let actual = git::object_id(frame.kind, payload, id_len).map_err(|err| bad(err.to_string()))?;
    if actual != frame.id {
        return Err(ApiError::bad_request(
            "object_id_mismatch",
            format!(
                "{} {} has content hashing to {}",
                frame.kind,
                short_hex(frame.id),
                short_hex(&actual)
            ),
        ));
    }
    match frame.kind {
        ObjectKind::Commit => {
            let commit = git::decode_commit(frame.id, payload, format)
                .map_err(|err| bad(err.to_string()))?;
            Ok(Some(commit))
        }
        ObjectKind::Tree => {
            git::decode_tree(payload, id_len).map_err(|err| bad(err.to_string()))?;
            Ok(None)
        }
        ObjectKind::Symlink => {
            std::str::from_utf8(payload).map_err(|_| bad("symlink target is not UTF-8".into()))?;
            Ok(None)
        }
        ObjectKind::File => Ok(None),
    }
}

/// The outcome of an ingest: the response, and the stored pack (if any
/// object was new).
pub struct Ingested {
    pub response: pb::PackUploadResponse,
    pub pack: Option<(Arc<PackMeta>, Arc<pb::PackIndex>)>,
}

/// Validates and stores an uploaded pack. `bases` names earlier uploads
/// whose objects may serve as delta bases.
pub async fn ingest_pack(project: &Project, body: Bytes, bases: &[String]) -> ApiResult<Ingested> {
    let id_len = project.id_len();
    let limits = project.limits();
    let base_overlay = project.load_overlay(bases).await?;
    let mut reader = PackReader::new(&body)?;
    let mut ingest = Ingest {
        project,
        body: &body,
        bases: &base_overlay,
        local: HashMap::new(),
        decoded: ByteLru::new(limits.ingest_cache_bytes),
    };
    let mut writer = PackWriter::new();
    let mut stored_offset = pack::HEADER_LEN as u64;
    let mut entries = Vec::new();
    let mut commits = Vec::new();
    let mut received = 0u64;

    while let Some(located) = reader.next_frame()? {
        received += 1;
        let frame = located.frame;
        if frame.id.len() != id_len || frame.base.is_some_and(|base| base.len() != id_len) {
            return Err(ApiError::bad_request(
                "bad_object_id",
                format!("{} {} has a bad id length", frame.kind, short_hex(frame.id)),
            ));
        }
        let key: ObjKey = (frame.kind, Bytes::copy_from_slice(frame.id));
        let base = match frame.base {
            Some(base_id) => Some(ingest.base_payload(frame.kind, base_id).await?),
            None => None,
        };
        let payload = frame.decode(base.as_deref(), limits.max_object_size)?;
        let commit = validate_payload(project, &frame, &payload)?;
        if ingest.local.contains_key(&key) {
            continue;
        }
        if project.has_object(frame.kind, frame.id) {
            ingest.local.insert(key, None);
            continue;
        }
        if let Some(commit) = commit {
            commits.push(pb::IndexedCommit {
                id: key.1.clone(),
                commit: Some(commit),
            });
        }

        let uploaded = &body[located.offset..located.offset + located.len];
        let mut entry = pb::PackIndexEntry {
            kind: frame.kind as u32,
            id: key.1.clone(),
            ..Default::default()
        };
        if let Some(base_id) = frame.base {
            // Store a self-contained copy, and keep the delta if it's smaller.
            let encoded = pack::encode_payload(&payload, None, limits.compression_level)?;
            let mut full = Vec::new();
            Frame {
                kind: frame.kind,
                encoding: encoded.encoding,
                id: frame.id,
                base: None,
                size: payload.len() as u64,
                data: &encoded.data,
            }
            .write_to(&mut full);
            entry.offset = stored_offset;
            entry.length = full.len() as u32;
            entry.encoding = encoded.encoding as u32;
            writer.push_encoded_frame(&full);
            stored_offset += full.len() as u64;
            if uploaded.len() < full.len() {
                entry.delta_base_id = Bytes::copy_from_slice(base_id);
                entry.delta_offset = stored_offset;
                entry.delta_length = uploaded.len() as u32;
                writer.push_encoded_frame(uploaded);
                stored_offset += uploaded.len() as u64;
            }
        } else {
            entry.offset = stored_offset;
            entry.length = uploaded.len() as u32;
            entry.encoding = frame.encoding as u32;
            writer.push_encoded_frame(uploaded);
            stored_offset += uploaded.len() as u64;
        }
        entries.push(entry);
        ingest.decoded.insert(key.clone(), Bytes::from(payload));
        ingest.local.insert(
            key,
            Some(LocalObject {
                offset: located.offset,
                len: located.len,
            }),
        );
    }

    if entries.is_empty() {
        tracing::info!(project = %project.key, received, "pack upload contained no new objects");
        return Ok(Ingested {
            response: pb::PackUploadResponse {
                pack_id: String::new(),
                objects_received: received,
                objects_stored: 0,
                commits_stored: 0,
            },
            pack: None,
        });
    }

    let (pack_bytes, _) = writer.finish_to_vec();
    let objects_stored = entries.len() as u64;
    let commits_stored = commits.len() as u64;
    let (file, index) = PackFile::build(entries, commits, pack_bytes);
    project.storage.put_pack(project.id, &file).await?;
    let pack_id = file.id.clone();
    tracing::info!(
        project = %project.key,
        pack = %pack_id,
        received,
        stored = objects_stored,
        commits = commits_stored,
        "stored pack"
    );
    let meta = Arc::new(file.meta());
    Ok(Ingested {
        response: pb::PackUploadResponse {
            pack_id,
            objects_received: received,
            objects_stored,
            commits_stored,
        },
        pack: Some((meta, Arc::new(index))),
    })
}
