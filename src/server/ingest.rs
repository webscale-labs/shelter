//! `POST .../packs`: receiving, validating and storing an uploaded pack.
//!
//! This is the only place where the server compresses anything for its own packs. Every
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
//!
//! # Limits
//!
//! A few bytes can decode to gigabytes, so an upload is never held in memory as a whole, neither as
//! it comes nor decoded:
//!
//! * A large upload is read from a file ([`Upload`]), and the stored pack is written to one
//!   ([`PackBuilder`]).
//! * Files over [`STREAMED`] are checked and copied piece by piece. Everything else has a limit
//!   ([`max_size`], [`MAX_DELTA_INPUT`]), and [`Limits::ingest_cache_bytes`] bounds the payloads
//!   kept as delta bases.
//! * A pack has at most [`Limits::max_pack_objects`] frames, which decode to at most
//!   [`Limits::max_pack_decoded`] bytes, and at most [`Limits::max_pack_commits`] bytes of commits,
//!   which its index keeps. The index and those of the base packs take at most
//!   [`Limits::max_index`] of memory ([`index_memory`]), for which an upload waits before it is
//!   decoded.
//! * An uploaded pack is decoded in a job ([`work::run`]), which stops when the client leaves.
//!
//! [`Limits::ingest_cache_bytes`]: crate::server::project::Limits::ingest_cache_bytes
//! [`Limits::max_pack_objects`]: crate::server::project::Limits::max_pack_objects
//! [`Limits::max_pack_decoded`]: crate::server::project::Limits::max_pack_decoded
//! [`Limits::max_pack_commits`]: crate::server::project::Limits::max_pack_commits
//! [`Limits::max_index`]: crate::server::project::Limits::max_index

use std::collections::HashMap;
use std::fs::File;
use std::ops::Range;
use std::os::unix::fs::FileExt as _;
use std::sync::Arc;

use bytes::Bytes;
use shelter_proto::ObjectKind;
use shelter_proto::byte_lru::ByteLru;
use shelter_proto::git;
use shelter_proto::ids::short_hex;
use shelter_proto::pack;
use shelter_proto::pack::CHECKSUM_LEN;
use shelter_proto::pack::Encoding;
use shelter_proto::pack::Frame;
use shelter_proto::pack::HEADER_LEN;
use shelter_proto::pack::MAX_DELTA_INPUT;
use shelter_proto::pack::Malformed;
use shelter_proto::pack::PackError;
use shelter_proto::pack::PayloadError;
use shelter_proto::pack::Record;
use shelter_proto::pack::ZstdPieces;
use shelter_proto::pack::parse_frame_header;
use shelter_proto::pack::parse_record;
use shelter_proto::pack::parse_single_frame;
use shelter_proto::pb;
use shelter_proto::walk::check_labels;

use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::index_memory;
use crate::server::pack_file::PackBuilder;
use crate::server::pack_file::PackFile;
use crate::server::project::ObjKey;
use crate::server::project::Overlay;
use crate::server::project::Project;
use crate::server::storage::Uploader;
use crate::server::storage::over_quota;
use crate::server::typeid::UserId;
use crate::server::work;

/// Files larger than this are never decoded as a whole.
const STREAMED: u64 = 8 << 20;

/// Bytes read from an upload at once, and decoded at once of a large file.
const PIECE: usize = 1 << 20;

/// Bytes read to parse a frame's header. One with IDs of the right length is shorter.
const MAX_HEADER: u64 = 256;

/// How much more than [`Limits::max_pack_decoded`](crate::server::project::Limits::max_pack_decoded)
/// a pack may make the server decode, because delta bases that are not cached are decoded again.
const BASE_WORK: u64 = 4;

/// What the index of a pack takes for a commit, besides its text.
const COMMIT_OVERHEAD: u64 = 512;

/// An uploaded pack.
pub enum Upload {
    Memory(Bytes),
    /// A file of that many bytes.
    File(File, u64),
}

impl Upload {
    fn len(&self) -> u64 {
        match self {
            Self::Memory(bytes) => bytes.len() as u64,
            Self::File(_, len) => *len,
        }
    }

    /// The bytes in `range`, which must be in the upload.
    fn read(&self, range: Range<u64>) -> ApiResult<Bytes> {
        match self {
            Self::Memory(bytes) => Ok(bytes.slice(range.start as usize..range.end as usize)),
            Self::File(file, _) => {
                let mut bytes = vec![0; (range.end - range.start) as usize];
                file.read_exact_at(&mut bytes, range.start)?;
                Ok(bytes.into())
            }
        }
    }
}

/// A frame of an upload, whose data may be too large to hold.
struct UploadedFrame {
    kind: ObjectKind,
    encoding: Encoding,
    id: Bytes,
    base: Option<Bytes>,
    size: u64,
    /// Where the frame is in the upload, and where its data starts there.
    range: Range<u64>,
    data: u64,
}

/// Reads the frames of an [`Upload`].
struct Frames<'a> {
    upload: &'a Upload,
    /// Where the next record starts, and where the trailer does.
    at: u64,
    end: u64,
    seen: u64,
    /// The last bytes read, and where they start.
    buffer: Bytes,
    buffer_at: u64,
}

impl<'a> Frames<'a> {
    /// The frames of an upload that passed [`Frames::check`].
    fn new(upload: &'a Upload) -> Self {
        Self {
            upload,
            at: HEADER_LEN as u64,
            end: upload.len() - CHECKSUM_LEN as u64,
            seen: 0,
            buffer: Bytes::new(),
            buffer_at: 0,
        }
    }

    /// Checks the header and the checksum of `upload`.
    async fn check(upload: &Upload) -> ApiResult<()> {
        let len = upload.len();
        let header = upload.read(0..len.min(HEADER_LEN as u64))?;
        if !header.starts_with(pack::MAGIC) {
            return Err(PackError::BadMagic.into());
        }
        if len < (HEADER_LEN + 2 + CHECKSUM_LEN) as u64 {
            return Err(PackError::Truncated.into());
        }
        pack::check_header(&header)?;
        let end = len - CHECKSUM_LEN as u64;
        let mut hasher = blake3::Hasher::new();
        let mut at = 0;
        while at < end {
            let next = end.min(at + PIECE as u64);
            hasher.update(&upload.read(at..next)?);
            at = next;
            work::pause().await;
        }
        if hasher.finalize().as_bytes()[..] != upload.read(end..len)?[..] {
            return Err(PackError::ChecksumMismatch.into());
        }
        Ok(())
    }

    /// The bytes in `range`, which must end before the trailer.
    fn read(&mut self, range: Range<u64>) -> ApiResult<Bytes> {
        let buffered = self.buffer_at + self.buffer.len() as u64;
        if range.start < self.buffer_at || range.end > buffered {
            let end = self
                .end
                .min(range.end.max(range.start.saturating_add(PIECE as u64)));
            self.buffer = self.upload.read(range.start..end)?;
            self.buffer_at = range.start;
        }
        let start = (range.start - self.buffer_at) as usize;
        let len = (range.end - range.start) as usize;
        Ok(self.buffer.slice(start..start + len))
    }

    /// The next frame, or `None` after the end record.
    fn next(&mut self) -> ApiResult<Option<UploadedFrame>> {
        let left = self.end - self.at;
        let head = self.read(self.at..self.at + left.min(MAX_HEADER))?;
        if head.first() == Some(&0) {
            let (Record::End { object_count }, len) = parse_record(&head)? else {
                return Err(PackError::Malformed(Malformed::ExpectedFrame).into());
            };
            if len as u64 != left {
                return Err(PackError::Malformed(Malformed::DataAfterEnd).into());
            }
            if object_count != self.seen {
                let actual = self.seen;
                return Err(PackError::CountMismatch {
                    declared: object_count,
                    actual,
                }
                .into());
            }
            return Ok(None);
        }
        let header = match parse_frame_header(&head) {
            Err(PackError::Truncated) if left > MAX_HEADER => {
                return Err(ApiError::bad_request(
                    "bad_object_id",
                    "a frame has a bad id length",
                ));
            }
            header => header?,
        };
        let data = self.at + header.len as u64;
        if header.data_len > self.end - data {
            return Err(PackError::Truncated.into());
        }
        let frame = UploadedFrame {
            kind: header.kind,
            encoding: header.encoding,
            id: Bytes::copy_from_slice(header.id),
            base: header.base.map(Bytes::copy_from_slice),
            size: header.size,
            range: self.at..data + header.data_len,
            data,
        };
        self.at = frame.range.end;
        self.seen += 1;
        Ok(Some(frame))
    }
}

struct Ingest<'a> {
    project: &'a Project,
    /// Earlier uploads named as delta-base sources.
    bases: &'a Overlay,
    /// Where the full frame of each object of the upload is in `stored`. `None` = object already
    /// published on the server (not stored again).
    local: HashMap<ObjKey, Option<Range<u64>>>,
    decoded: ByteLru<ObjKey>,
    /// The frames of the stored pack.
    stored: PackBuilder,
    /// Bytes that the server may still decode.
    work: u64,
}

impl Ingest<'_> {
    /// Returns the payload of a delta base: an earlier object in the
    /// upload, a published object, or an object of a `?base=` pack.
    ///
    /// An evicted object of the upload comes from its full frame in the stored pack, never from
    /// the uploaded delta. So the work doesn't grow with the chain of deltas below it, and deltas
    /// that name each other as bases, which a `?base=` pack makes possible, are no loop.
    async fn base_payload(&mut self, frame: &UploadedFrame, base_id: &Bytes) -> ApiResult<Bytes> {
        let (kind, max) = (frame.kind, MAX_DELTA_INPUT as u64);
        let key: ObjKey = (kind, base_id.clone());
        let payload = if let Some(payload) = self.decoded.get(&key) {
            Some(payload)
        } else if let Some(Some(range)) = self.local.get(&key) {
            // A frame can be longer than its payload, but not one that somebody would make.
            if range.end - range.start > 2 * max {
                None
            } else {
                let bytes = self.stored.read(range.clone())?;
                let base = parse_single_frame(&bytes)?;
                match base.size <= max {
                    true => Some(Bytes::from(base.decode(None, max)?)),
                    false => None,
                }
            }
        } else if self.project.has_object_in(Some(self.bases), kind, base_id) {
            let bases = Some(self.bases);
            self.project
                .read_payload_within(bases, kind, base_id, max)
                .await?
        } else {
            return Err(ApiError::bad_request(
                "missing_delta_base",
                format!("delta base {kind} {} not found", short_hex(base_id)),
            ));
        };
        let Some(payload) = payload.filter(|base| base.len() as u64 + frame.size <= max) else {
            return Err(ApiError::bad_request(
                "bad_pack",
                format!(
                    "{kind} {} and its delta base have more than {MAX_DELTA_INPUT} bytes",
                    short_hex(&frame.id)
                ),
            ));
        };
        if self.decoded.get(&key).is_none() {
            self.spend(payload.len() as u64)?;
            self.decoded.insert(key, payload.clone());
        }
        Ok(payload)
    }

    /// Counts `bytes` that were or will be decoded.
    fn spend(&mut self, bytes: u64) -> ApiResult<()> {
        self.work = self.work.checked_sub(bytes).ok_or_else(|| {
            ApiError::too_large("the deltas of the pack take too long to decode; split it")
        })?;
        Ok(())
    }

    /// Appends the encoded `frame` to the stored pack, and gives where it is.
    fn store(&mut self, frame: &[u8]) -> ApiResult<Range<u64>> {
        let start = self.stored.push_frame(frame)?;
        Ok(start..self.stored.position())
    }

    /// Checks a full frame of a large file piece by piece, and appends it to the stored pack if it
    /// is `new`. Gives where it is there.
    async fn stream(
        &mut self,
        frames: &mut Frames<'_>,
        frame: &UploadedFrame,
        new: bool,
    ) -> ApiResult<Range<u64>> {
        let bad = |source| PackError::Decode {
            kind: frame.kind,
            id: short_hex(&frame.id),
            source,
        };
        let start = self.stored.position();
        if new {
            let header = frames.read(frame.range.start..frame.data)?;
            self.stored.push_part(&header, false)?;
        }
        let mut hasher = git::ObjectHasher::new(frame.kind, frame.size);
        let mut decoder = match frame.encoding {
            Encoding::Raw => None,
            _ => Some(ZstdPieces::new().map_err(bad)?),
        };
        let mut decoded = 0;
        let mut at = frame.data;
        while at < frame.range.end {
            let next = frame.range.end.min(at + PIECE as u64);
            let data = frames.read(at..next)?;
            if let Some(decoder) = &mut decoder {
                if at == frame.data {
                    pack::check_zstd_start(&data).map_err(bad)?;
                }
                let mut rest = &data[..];
                loop {
                    if decoder.is_finished() && !rest.is_empty() {
                        return Err(bad(PayloadError::NotOneFrame).into());
                    }
                    let (piece, taken) = decoder.decode(rest, PIECE).map_err(bad)?;
                    rest = &rest[taken..];
                    decoded += piece.len() as u64;
                    if decoded > frame.size {
                        return Err(bad(PayloadError::TooLong).into());
                    }
                    hasher.update(&piece);
                    work::pause().await;
                    // Less than a full piece: the decoder has nothing left to give.
                    if rest.is_empty() && piece.len() < PIECE {
                        break;
                    }
                }
            } else {
                hasher.update(&data);
                decoded += data.len() as u64;
            }
            if new {
                self.stored.push_part(&data, next == frame.range.end)?;
            }
            at = next;
            work::pause().await;
        }
        if decoder.is_some_and(|decoder| !decoder.is_finished()) {
            return Err(bad(PayloadError::TruncatedFrame).into());
        }
        if decoded != frame.size {
            return Err(bad(PayloadError::SizeMismatch {
                decoded: decoded as usize,
                declared: frame.size as usize,
            })
            .into());
        }
        check_id(frame.kind, &frame.id, &hasher.finish())?;
        Ok(start..self.stored.position())
    }
}

fn bad_object(kind: ObjectKind, id: &[u8], message: impl std::fmt::Display) -> ApiError {
    ApiError::bad_request("bad_object", format!("{kind} {}: {message}", short_hex(id)))
}

/// Refuses the object `id` whose content hashes to `actual` if that is another ID.
fn check_id(kind: ObjectKind, id: &[u8], actual: &[u8]) -> ApiResult<()> {
    if actual == id {
        return Ok(());
    }
    Err(ApiError::bad_request(
        "object_id_mismatch",
        format!(
            "{kind} {} has content hashing to {}",
            short_hex(id),
            short_hex(actual)
        ),
    ))
}

/// The largest payload of an object of `kind`; files may have `max_object_size` bytes.
fn max_size(kind: ObjectKind, max_object_size: u64) -> u64 {
    let max = match kind {
        ObjectKind::Commit => git::MAX_COMMIT_SIZE,
        ObjectKind::Tree => git::MAX_TREE_SIZE,
        ObjectKind::Symlink => git::MAX_SYMLINK_SIZE,
        ObjectKind::File => max_object_size,
    };
    max.min(max_object_size)
}

/// Checks that `payload` is the Git object `frame.id` and decodes commits.
fn validate_payload(
    project: &Project,
    frame: &UploadedFrame,
    payload: &[u8],
) -> ApiResult<Option<pb::Commit>> {
    let format = project.format();
    let id_len = format.object_id_length as usize;
    let id = &frame.id;
    let bad = |message: String| bad_object(frame.kind, id, message);
    let actual = git::object_id(frame.kind, payload, id_len).map_err(|err| bad(err.to_string()))?;
    check_id(frame.kind, id, &actual)?;
    match frame.kind {
        ObjectKind::Commit => {
            let commit =
                git::decode_commit(id, payload, format).map_err(|err| bad(err.to_string()))?;
            check_labels(&commit).map_err(|err| {
                let err = ApiError::from(err);
                let message = format!("commit {}: {}", hex::encode(id), err.message);
                ApiError { message, ..err }
            })?;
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

/// Validates and stores a pack that `user` uploaded. `bases` names earlier uploads whose objects
/// may serve as delta bases.
pub async fn receive_pack(
    project: &Arc<Project>,
    upload: Upload,
    bases: &[String],
    user: &UserId,
) -> ApiResult<pb::PackUploadResponse> {
    let quota = project.limits().upload_quota;
    let used = project.storage.uploaded_bytes(user).await?;
    let left = quota.checked_sub(used).filter(|left| *left > 0);
    let left = left.ok_or_else(|| over_quota(quota))?;
    let bases = project.open_unpublished(bases).await?;
    let work = &project.caches().work;
    let (upload, contents) = work
        .decode(move || async move {
            let contents = Contents::of(&upload).await?;
            Ok((upload, contents))
        })
        .await?;
    let room = project.admit(&bases, contents.memory_at_most()).await?;
    let bases = project.read_unpublished(bases).await?;
    let decoding = project.clone();
    let decoded = work
        .decode(move || async move {
            // Also when the request ends before this does.
            let _room = room;
            decode_pack(&decoding, &upload, contents, &bases, left).await
        })
        .await?;
    store(project, decoded, Some(Uploader { user, quota })).await
}

/// Validates and stores a pack that the server made. `bases` names earlier uploads
/// whose objects may serve as delta bases.
pub async fn ingest_pack(
    project: &Project,
    body: Bytes,
    bases: &[String],
) -> ApiResult<pb::PackUploadResponse> {
    let bases = project.load_overlay(bases).await?;
    let upload = Upload::Memory(body);
    let contents = Contents::of(&upload).await?;
    let decoded = decode_pack(project, &upload, contents, &bases, u64::MAX).await?;
    store(project, decoded, None).await
}

/// What the headers of the frames of an upload tell.
#[derive(Clone, Copy, Default)]
pub(crate) struct Contents {
    objects: u64,
    deltas: u64,
    commits: u64,
    /// Decoded bytes of the commits.
    commit_bytes: u64,
}

impl Contents {
    /// Checks the header and the checksum of `upload`, and counts its frames.
    pub(crate) async fn of(upload: &Upload) -> ApiResult<Self> {
        Frames::check(upload).await?;
        let mut frames = Frames::new(upload);
        let mut contents = Self::default();
        // What is wrong with a frame is reported when it is decoded.
        while let Ok(Some(frame)) = frames.next() {
            contents.objects += 1;
            contents.deltas += u64::from(frame.base.is_some());
            if frame.kind == ObjectKind::Commit {
                contents.commits += 1;
                contents.commit_bytes = contents.commit_bytes.saturating_add(frame.size);
            }
            work::pause().await;
        }
        Ok(contents)
    }

    /// The most memory that the index of its pack can take.
    pub(crate) fn memory_at_most(&self) -> u64 {
        let full = self.objects - self.deltas;
        (full * index_memory::of_object(false) + self.deltas * index_memory::of_object(true))
            .saturating_add(index_memory::of_commits_at_most(
                self.commits,
                self.commit_bytes,
            ))
    }
}

/// A pack that passed every check.
struct Decoded {
    /// Its frames, redundant ones too.
    received: u64,
    /// The pack to store, if it has new objects, with their number and that of the commits.
    pack: Option<(PackFile, u64, u64)>,
}

/// Checks `upload` and writes the pack to store, which may have at most `room` bytes.
async fn decode_pack(
    project: &Project,
    upload: &Upload,
    contents: Contents,
    bases: &Overlay,
    room: u64,
) -> ApiResult<Decoded> {
    let id_len = project.id_len();
    let limits = project.limits();
    let mut frames = Frames::new(upload);
    // Tables that grow take up to three times as much.
    let objects = contents.objects.min(limits.max_pack_objects) as usize;
    let commits = contents.commits.min(limits.max_pack_objects) as usize;
    let mut ingest = Ingest {
        project,
        bases,
        local: HashMap::with_capacity(objects),
        decoded: ByteLru::new(limits.ingest_cache_bytes),
        stored: PackBuilder::new(project.storage.local_dir())?,
        work: limits.max_pack_decoded.saturating_mul(BASE_WORK),
    };
    let mut entries = Vec::with_capacity(objects);
    let mut commits = Vec::with_capacity(commits);
    let (mut decoded, mut commit_bytes) = (0u64, 0u64);
    let mut memory = bases.index_memory();
    let mut take_memory = |bytes: u64| {
        memory += bytes;
        if memory <= limits.max_index {
            return Ok(());
        }
        Err(ApiError::too_large(format!(
            "the commits and the object list of the pack, with those of its base packs, need more \
             than {} MiB of memory; split it",
            limits.max_index >> 20
        )))
    };

    while let Some(frame) = frames.next()? {
        work::pause().await;
        if frame.id.len() != id_len || frame.base.as_ref().is_some_and(|base| base.len() != id_len)
        {
            return Err(ApiError::bad_request(
                "bad_object_id",
                format!(
                    "{} {} has a bad id length",
                    frame.kind,
                    short_hex(&frame.id)
                ),
            ));
        }
        let limit = max_size(frame.kind, limits.max_object_size);
        if frame.size > limit {
            return Err(PackError::TooLarge {
                kind: frame.kind,
                id: short_hex(&frame.id),
                size: frame.size,
                limit,
            }
            .into());
        }
        // Empty blocks could make it as long as the pack.
        let data_len = frame.range.end - frame.data;
        let whole_file = frame.base.is_none() && frame.kind == ObjectKind::File;
        if !whole_file && data_len > STREAMED + frame.size {
            return Err(ApiError::bad_request(
                "bad_pack",
                format!(
                    "{} {} has {data_len} bytes of data for a payload of {}",
                    frame.kind,
                    short_hex(&frame.id),
                    frame.size
                ),
            ));
        }
        decoded += frame.size;
        if decoded > limits.max_pack_decoded {
            return Err(ApiError::too_large(format!(
                "the objects of the pack have more than {} bytes; split it",
                limits.max_pack_decoded
            )));
        }
        if frames.seen > limits.max_pack_objects {
            return Err(ApiError::too_large(format!(
                "the pack has more than {} objects; split it",
                limits.max_pack_objects
            )));
        }
        ingest.spend(frame.size)?;

        let key: ObjKey = (frame.kind, frame.id.clone());
        let known = ingest.local.contains_key(&key);
        if !known {
            take_memory(index_memory::of_object(frame.base.is_some()))?;
        }
        let new = !known && !project.has_object(frame.kind, &frame.id);
        let mut entry = pb::PackIndexEntry {
            kind: frame.kind as u32,
            id: frame.id.clone(),
            encoding: frame.encoding as u32,
            ..Default::default()
        };
        let full = if whole_file && frame.size.max(data_len) > STREAMED {
            ingest.stream(&mut frames, &frame, new).await?
        } else {
            let base = match &frame.base {
                Some(base_id) => Some(ingest.base_payload(&frame, base_id).await?),
                None => None,
            };
            let uploaded = frames.read(frame.range.clone())?;
            let payload = parse_single_frame(&uploaded)?.decode(base.as_deref(), limit)?;
            let commit = validate_payload(project, &frame, &payload)?;
            if !new {
                if !known {
                    ingest.local.insert(key, None);
                }
                continue;
            }
            if let Some(commit) = commit {
                commit_bytes += payload.len() as u64 + COMMIT_OVERHEAD;
                if commit_bytes > limits.max_pack_commits {
                    return Err(ApiError::too_large(format!(
                        "the commits of the pack have more than {} bytes; split it",
                        limits.max_pack_commits
                    )));
                }
                take_memory(index_memory::of_commit(&commit))?;
                commits.push(pb::IndexedCommit {
                    id: frame.id.clone(),
                    commit: Some(commit),
                });
            }
            let full = if let Some(base_id) = &frame.base {
                // Store a self-contained copy, and keep the delta if it's smaller.
                let encoded = pack::encode_payload(&payload, None, limits.compression_level)?;
                let mut full = Vec::new();
                Frame {
                    kind: frame.kind,
                    encoding: encoded.encoding,
                    id: &frame.id,
                    base: None,
                    size: frame.size,
                    data: &encoded.data,
                }
                .write_to(&mut full);
                entry.encoding = encoded.encoding as u32;
                let stored = ingest.store(&full)?;
                if uploaded.len() < full.len() {
                    entry.delta_base_id = base_id.clone();
                    let delta = ingest.store(&uploaded)?;
                    entry.delta_offset = delta.start;
                    entry.delta_length = (delta.end - delta.start) as u32;
                }
                stored
            } else {
                ingest.store(&uploaded)?
            };
            ingest.decoded.insert(key.clone(), Bytes::from(payload));
            full
        };
        if ingest.stored.position() > room {
            return Err(over_quota(limits.upload_quota));
        }
        if new {
            entry.offset = full.start;
            entry.length = (full.end - full.start) as u32;
            entries.push(entry);
        }
        if !known {
            ingest.local.insert(key, new.then_some(full));
        }
    }

    let received = frames.seen;
    drop(ingest.local);
    let (objects, commits_stored) = (entries.len() as u64, commits.len() as u64);
    let pack = match objects {
        0 => None,
        _ => {
            let (file, _) = ingest.stored.finish(entries, commits)?;
            Some((file, objects, commits_stored))
        }
    };
    Ok(Decoded { received, pack })
}

/// Stores a pack that passed every check.
async fn store(
    project: &Project,
    decoded: Decoded,
    uploader: Option<Uploader<'_>>,
) -> ApiResult<pb::PackUploadResponse> {
    let received = decoded.received;
    let Some((file, objects_stored, commits_stored)) = decoded.pack else {
        tracing::info!(project = %project.key, received, "pack upload contained no new objects");
        return Ok(pb::PackUploadResponse {
            pack_id: String::new(),
            objects_received: received,
            objects_stored: 0,
            commits_stored: 0,
        });
    };
    let stored = project.storage.put_pack(project.id, &file, uploader);
    let pack_id = stored.await?.id;
    tracing::info!(
        project = %project.key,
        pack = %pack_id,
        received,
        stored = objects_stored,
        commits = commits_stored,
        "stored pack"
    );
    Ok(pb::PackUploadResponse {
        pack_id,
        objects_received: received,
        objects_stored,
        commits_stored,
    })
}
