//! The Shelter pack format.
//!
//! A pack is a self-describing, streamable sequence of object frames:
//!
//! ```text
//! pack    = header frame* end trailer
//! header  = "SHPK" version:u8 flags:u8 reserved:u16      (8 bytes, version = 1)
//! frame   = kind:u8 encoding:u8
//!           varint(id_len) id
//!           [varint(base_len) base_id]                  (only if encoding = zstd-delta)
//!           varint(size)                                (decoded payload size)
//!           varint(data_len) data
//! end     = 0x00 varint(object_count)
//! trailer = BLAKE3(header .. end)                       (32 bytes, the pack checksum)
//! ```
//!
//! The trailer is the pack checksum. Pack IDs name the server's stored pack
//! files and are not derived from the wire format. Payloads are defined by
//! the repository's object format (raw Git object bodies for `git`).
//! Encodings:
//!
//! * `raw` (0): `data` is the payload.
//! * `zstd` (1): `data` is a single zstd frame.
//! * `zstd-delta` (2): `data` is a single zstd frame compressed with the
//!   payload of `base_id` (an object of the same kind) referenced as a
//!   raw-content prefix, i.e. `ZSTD_CCtx_refPrefix` / `zstd --patch-from`.
//!
//! A fetch response may end with an *abort record*, `0xFF varint(len)
//! Error`, in place of the end record and trailer, if the client listed the
//! `abort-record` capability. Only [`PackDecoder::with_abort_records`]
//! accepts it.
//!
//! [`PackReader`] reads a complete in-memory pack; [`PackDecoder`] decodes a
//! pack incrementally as its bytes arrive.

use bytes::Bytes;
use prost::Message as _;
use thiserror::Error;
use zstd::zstd_safe;

use crate::ids::ObjectKind;
use crate::ids::short_hex;
use crate::pb;
use crate::varint;

pub const MAGIC: &[u8; 4] = b"SHPK";
pub const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 8;
pub const CHECKSUM_LEN: usize = 32;
const END_MARKER: u8 = 0;
/// Starts an abort record (fetch responses with the `abort-record`
/// capability only).
const ABORT_MARKER: u8 = 0xff;
/// Largest `Error` message an abort record may carry.
const MAX_ABORT_LEN: u64 = 1 << 20;

/// Default zstd level for newly encoded frames.
pub const DEFAULT_COMPRESSION_LEVEL: i32 = 3;
/// Payloads smaller than this are always sent raw.
const MIN_COMPRESS_SIZE: usize = 64;
/// Largest window (log2) a delta frame may use. Receivers MUST support it.
const MAX_WINDOW_LOG: u32 = 27;
/// Delta compression is only attempted if base + payload fit in the window.
pub const MAX_DELTA_INPUT: usize = 1 << MAX_WINDOW_LOG;
/// Deltas of payloads up to this size are also compared with plain zstd.
/// For larger payloads the base ID a delta frame carries is negligible.
const DELTA_COMPARE_MAX: usize = 4096;

/// How a frame's `data` encodes the object payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Encoding {
    Raw = 0,
    Zstd = 1,
    ZstdDelta = 2,
}

impl TryFrom<u8> for Encoding {
    /// The rejected value.
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, u8> {
        match value {
            0 => Ok(Self::Raw),
            1 => Ok(Self::Zstd),
            2 => Ok(Self::ZstdDelta),
            _ => Err(value),
        }
    }
}

#[derive(Debug, Error)]
pub enum PackError {
    #[error("not a Shelter pack (bad magic)")]
    BadMagic,
    #[error("unsupported pack version {0}")]
    UnsupportedVersion(u8),
    #[error("pack is truncated")]
    Truncated,
    #[error("malformed pack: {0}")]
    Malformed(#[from] Malformed),
    #[error("pack checksum mismatch")]
    ChecksumMismatch,
    #[error("pack declares {declared} objects but contains {actual}")]
    CountMismatch { declared: u64, actual: u64 },
    #[error("{kind} {id} is too large ({size} bytes, limit {limit})")]
    TooLarge {
        kind: ObjectKind,
        id: String,
        size: u64,
        limit: u64,
    },
    #[error("failed to decode {kind} {id}: {source}")]
    Decode {
        kind: ObjectKind,
        id: String,
        source: PayloadError,
    },
    #[error("compression failed: {0}")]
    Compress(&'static str),
    #[error("the sender aborted the pack: {message} (error `{code}`)")]
    Aborted { code: String, message: String },
}

/// How a pack violates the format.
#[derive(Debug, Error)]
pub enum Malformed {
    #[error("unknown pack flags {0:#04x}")]
    UnknownFlags(u8),
    #[error("unknown object kind {0}")]
    UnknownKind(u8),
    #[error("unknown encoding {0}")]
    UnknownEncoding(u8),
    #[error("empty object id")]
    EmptyId,
    #[error("invalid delta base for {kind} {id}")]
    InvalidDeltaBase { kind: ObjectKind, id: String },
    #[error("raw {kind} {id} has size {size} but {data_len} bytes of data")]
    RawSizeMismatch {
        kind: ObjectKind,
        id: String,
        size: u64,
        data_len: u64,
    },
    #[error("invalid varint")]
    InvalidVarint,
    #[error("data after end record")]
    DataAfterEnd,
    #[error("data after pack trailer")]
    DataAfterTrailer,
    #[error("{0}-byte abort record")]
    AbortRecordTooLarge(u64),
    #[error("malformed abort record: {0}")]
    AbortRecord(prost::DecodeError),
    #[error("trailing bytes after frame")]
    TrailingBytes,
    #[error("expected frame, got end")]
    ExpectedFrame,
}

/// Why a frame's data does not decode to its payload.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum PayloadError {
    #[error("missing delta base")]
    MissingBase,
    #[error("data is a skippable zstd frame")]
    SkippableFrame,
    #[error("data is not exactly one zstd frame")]
    NotOneFrame,
    #[error("decoded more than the declared size")]
    TooLong,
    #[error("the zstd frame needs a window of more than 2^{MAX_WINDOW_LOG} bytes")]
    WindowTooLarge,
    #[error("truncated zstd frame")]
    TruncatedFrame,
    #[error("decoded {decoded} bytes, frame declares {declared}")]
    SizeMismatch { decoded: usize, declared: usize },
    #[error("{0}")]
    Zstd(&'static str),
}

/// A borrowed view of one object frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    pub kind: ObjectKind,
    pub encoding: Encoding,
    pub id: &'a [u8],
    /// Delta base; present iff `encoding == ZstdDelta`.
    pub base: Option<&'a [u8]>,
    /// Size of the decoded payload.
    pub size: u64,
    pub data: &'a [u8],
}

/// A record in the frame sequence.
#[derive(Clone, Debug)]
pub enum Record<'a> {
    Object(Frame<'a>),
    End { object_count: u64 },
}

impl Frame<'_> {
    /// Appends the encoded frame to `out`.
    pub fn write_to(&self, out: &mut Vec<u8>) {
        debug_assert_eq!(self.base.is_some(), self.encoding == Encoding::ZstdDelta);
        out.push(self.kind as u8);
        out.push(self.encoding as u8);
        write_bytes(self.id, out);
        if let Some(base) = self.base {
            write_bytes(base, out);
        }
        varint::encode(self.size, out);
        write_bytes(self.data, out);
    }

    pub fn encoded_len(&self) -> usize {
        let bytes_len = |b: &[u8]| varint::encoded_len(b.len() as u64) + b.len();
        2 + bytes_len(self.id)
            + self.base.map_or(0, bytes_len)
            + varint::encoded_len(self.size)
            + bytes_len(self.data)
    }

    /// Decodes this frame's payload. `base_payload` must be the payload of
    /// `self.base` for delta frames.
    pub fn decode(&self, base_payload: Option<&[u8]>, max_size: u64) -> Result<Vec<u8>, PackError> {
        if self.size > max_size {
            return Err(PackError::TooLarge {
                kind: self.kind,
                id: short_hex(self.id),
                size: self.size,
                limit: max_size,
            });
        }
        let decode_err = |source: PayloadError| PackError::Decode {
            kind: self.kind,
            id: short_hex(self.id),
            source,
        };
        let size = self.size as usize;
        let out = match self.encoding {
            Encoding::Raw => self.data.to_vec(),
            Encoding::Zstd => decompress(self.data, size, None).map_err(decode_err)?,
            Encoding::ZstdDelta => {
                let base = base_payload.ok_or_else(|| decode_err(PayloadError::MissingBase))?;
                decompress(self.data, size, Some(base)).map_err(decode_err)?
            }
        };
        if out.len() != size {
            return Err(decode_err(PayloadError::SizeMismatch {
                decoded: out.len(),
                declared: size,
            }));
        }
        Ok(out)
    }
}

/// The header of an object frame: everything before its `data`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameHeader<'a> {
    pub kind: ObjectKind,
    pub encoding: Encoding,
    pub id: &'a [u8],
    /// Delta base; present iff `encoding == ZstdDelta`.
    pub base: Option<&'a [u8]>,
    /// Size of the decoded payload.
    pub size: u64,
    /// Length of `data`, which follows the header.
    pub data_len: u64,
    /// Bytes the header occupies.
    pub len: usize,
}

/// The longest header of a frame without a delta base whose ID has `id_len` bytes.
pub fn max_frame_header_len(id_len: usize) -> usize {
    2 + varint::encoded_len(id_len as u64) + id_len + 2 * varint::MAX_LEN
}

/// Parses the header of the frame at the start of `buf`, which may end anywhere after it: the
/// decoded size of an object is known without its data.
pub fn parse_frame_header(buf: &[u8]) -> Result<FrameHeader<'_>, PackError> {
    let mut cursor = Cursor { buf, pos: 0 };
    let kind_byte = cursor.byte()?;
    frame_header(&mut cursor, kind_byte)
}

fn frame_header<'a>(cursor: &mut Cursor<'a>, kind_byte: u8) -> Result<FrameHeader<'a>, PackError> {
    let kind = ObjectKind::try_from(kind_byte).map_err(Malformed::UnknownKind)?;
    let encoding = Encoding::try_from(cursor.byte()?).map_err(Malformed::UnknownEncoding)?;
    let id = cursor.bytes()?;
    if id.is_empty() {
        return Err(Malformed::EmptyId.into());
    }
    let base = if encoding == Encoding::ZstdDelta {
        let base = cursor.bytes()?;
        if base.is_empty() || base == id {
            return Err(Malformed::InvalidDeltaBase {
                kind,
                id: short_hex(id),
            }
            .into());
        }
        Some(base)
    } else {
        None
    };
    let size = cursor.varint()?;
    let data_len = cursor.varint()?;
    if encoding == Encoding::Raw && data_len != size {
        return Err(Malformed::RawSizeMismatch {
            kind,
            id: short_hex(id),
            size,
            data_len,
        }
        .into());
    }
    Ok(FrameHeader {
        kind,
        encoding,
        id,
        base,
        size,
        data_len,
        len: cursor.pos,
    })
}

/// Parses one record from the start of `buf`. Returns the record and the
/// number of bytes it occupies.
pub fn parse_record(buf: &[u8]) -> Result<(Record<'_>, usize), PackError> {
    let mut cursor = Cursor { buf, pos: 0 };
    let kind_byte = cursor.byte()?;
    if kind_byte == END_MARKER {
        let object_count = cursor.varint()?;
        return Ok((Record::End { object_count }, cursor.pos));
    }
    let header = frame_header(&mut cursor, kind_byte)?;
    let data = cursor.take(header.data_len)?;
    let frame = Frame {
        kind: header.kind,
        encoding: header.encoding,
        id: header.id,
        base: header.base,
        size: header.size,
        data,
    };
    Ok((Record::Object(frame), cursor.pos))
}

/// Parses a buffer that contains exactly one frame (e.g. a range read from a
/// stored pack).
pub fn parse_single_frame(buf: &[u8]) -> Result<Frame<'_>, PackError> {
    match parse_record(buf)? {
        (Record::Object(frame), len) if len == buf.len() => Ok(frame),
        (Record::Object(_), _) => Err(Malformed::TrailingBytes.into()),
        (Record::End { .. }, _) => Err(Malformed::ExpectedFrame.into()),
    }
}

fn write_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    varint::encode(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn byte(&mut self) -> Result<u8, PackError> {
        let byte = *self.buf.get(self.pos).ok_or(PackError::Truncated)?;
        self.pos += 1;
        Ok(byte)
    }

    fn varint(&mut self) -> Result<u64, PackError> {
        let (value, len) = varint::decode(&self.buf[self.pos..]).map_err(|err| match err {
            varint::DecodeError::Truncated => PackError::Truncated,
            varint::DecodeError::Malformed => Malformed::InvalidVarint.into(),
        })?;
        self.pos += len;
        Ok(value)
    }

    fn bytes(&mut self) -> Result<&'a [u8], PackError> {
        let len = self.varint()?;
        self.take(len)
    }

    fn take(&mut self, len: u64) -> Result<&'a [u8], PackError> {
        let len = usize::try_from(len).map_err(|_| PackError::Truncated)?;
        let end = self.pos.checked_add(len).ok_or(PackError::Truncated)?;
        let bytes = self.buf.get(self.pos..end).ok_or(PackError::Truncated)?;
        self.pos = end;
        Ok(bytes)
    }
}

/// Incrementally builds a pack.
///
/// Frames are buffered; [`PackWriter::take_buffered`] drains the buffer so
/// that the pack can be streamed while it is being produced.
pub struct PackWriter {
    buf: Vec<u8>,
    hasher: blake3::Hasher,
    object_count: u64,
}

impl Default for PackWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl PackWriter {
    pub fn new() -> Self {
        let mut buf = Vec::with_capacity(64 * 1024);
        buf.extend_from_slice(MAGIC);
        buf.extend_from_slice(&[VERSION, 0, 0, 0]);
        Self {
            buf,
            hasher: blake3::Hasher::new(),
            object_count: 0,
        }
    }

    pub fn push_frame(&mut self, frame: &Frame<'_>) {
        frame.write_to(&mut self.buf);
        self.object_count += 1;
    }

    /// Appends an already-encoded frame (e.g. copied out of a stored pack).
    /// The caller is responsible for `bytes` containing exactly one valid
    /// frame.
    pub fn push_encoded_frame(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        self.object_count += 1;
    }

    /// Appends the next bytes of one already-encoded frame that is too large to hold in memory.
    /// `last` ends the frame.
    pub fn push_frame_part(&mut self, bytes: &[u8], last: bool) {
        self.buf.extend_from_slice(bytes);
        self.object_count += u64::from(last);
    }

    /// Encodes `payload` (choosing raw, zstd or zstd-delta) and appends it.
    pub fn push_object(
        &mut self,
        kind: ObjectKind,
        id: &[u8],
        payload: &[u8],
        base: Option<(&[u8], &[u8])>,
        level: i32,
    ) -> Result<(), PackError> {
        let encoded = encode_payload(payload, base, level)?;
        let frame = Frame {
            kind,
            encoding: encoded.encoding,
            id,
            base: match encoded.encoding {
                Encoding::ZstdDelta => base.map(|(base_id, _)| base_id),
                _ => None,
            },
            size: payload.len() as u64,
            data: &encoded.data,
        };
        self.push_frame(&frame);
        Ok(())
    }

    pub fn object_count(&self) -> u64 {
        self.object_count
    }

    /// The bytes buffered but not yet taken. Until the first [`PackWriter::take_buffered`], an
    /// offset in them is one in the pack.
    pub fn buffered(&self) -> &[u8] {
        &self.buf
    }

    /// Number of bytes buffered but not yet taken.
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// Returns (and hashes) the buffered bytes.
    pub fn take_buffered(&mut self) -> Vec<u8> {
        self.hasher.update(&self.buf);
        std::mem::take(&mut self.buf)
    }

    /// Writes the end record and the trailer (pack checksum). Returns the
    /// remaining bytes and the checksum.
    pub fn finish(mut self) -> (Vec<u8>, [u8; CHECKSUM_LEN]) {
        self.buf.push(END_MARKER);
        varint::encode(self.object_count, &mut self.buf);
        self.hasher.update(&self.buf);
        let checksum: [u8; CHECKSUM_LEN] = self.hasher.finalize().into();
        self.buf.extend_from_slice(&checksum);
        (self.buf, checksum)
    }

    /// Convenience for non-streaming use: returns the complete pack.
    pub fn finish_to_vec(mut self) -> (Vec<u8>, [u8; CHECKSUM_LEN]) {
        let mut out = self.take_buffered();
        let (rest, checksum) = self.finish();
        out.extend_from_slice(&rest);
        (out, checksum)
    }
}

/// Reads a complete, in-memory pack.
pub struct PackReader<'a> {
    data: &'a [u8],
    body_end: usize,
    pos: usize,
    seen: u64,
    done: bool,
    checksum: [u8; CHECKSUM_LEN],
}

/// A frame together with its location inside the pack.
#[derive(Clone, Debug)]
pub struct LocatedFrame<'a> {
    pub offset: usize,
    pub len: usize,
    pub frame: Frame<'a>,
}

impl<'a> PackReader<'a> {
    /// Validates the header and trailer checksum.
    pub fn new(data: &'a [u8]) -> Result<Self, PackError> {
        if data.len() < 4 || &data[..4] != MAGIC {
            return Err(PackError::BadMagic);
        }
        if data.len() < HEADER_LEN + 2 + CHECKSUM_LEN {
            return Err(PackError::Truncated);
        }
        check_header(&data[..HEADER_LEN])?;
        let (body, checksum) = data
            .split_last_chunk::<CHECKSUM_LEN>()
            .ok_or(PackError::Truncated)?;
        if blake3::hash(body).as_bytes() != checksum {
            return Err(PackError::ChecksumMismatch);
        }
        Ok(Self {
            data,
            body_end: body.len(),
            pos: HEADER_LEN,
            seen: 0,
            done: false,
            checksum: *checksum,
        })
    }

    pub fn checksum(&self) -> [u8; CHECKSUM_LEN] {
        self.checksum
    }

    /// Returns the next frame, or `None` after the end record (whose object
    /// count has then been verified).
    pub fn next_frame(&mut self) -> Result<Option<LocatedFrame<'a>>, PackError> {
        if self.done {
            return Ok(None);
        }
        let offset = self.pos;
        let (record, len) = parse_record(&self.data[offset..self.body_end])?;
        self.pos += len;
        match record {
            Record::Object(frame) => {
                self.seen += 1;
                Ok(Some(LocatedFrame { offset, len, frame }))
            }
            Record::End { object_count } => {
                self.done = true;
                if self.pos != self.body_end {
                    return Err(Malformed::DataAfterEnd.into());
                }
                if object_count != self.seen {
                    return Err(PackError::CountMismatch {
                        declared: object_count,
                        actual: self.seen,
                    });
                }
                Ok(None)
            }
        }
    }
}

/// Validates the 8-byte pack header.
pub fn check_header(header: &[u8]) -> Result<(), PackError> {
    if &header[..4] != MAGIC {
        return Err(PackError::BadMagic);
    }
    if header[4] != VERSION {
        return Err(PackError::UnsupportedVersion(header[4]));
    }
    if header[5] != 0 {
        // No flags are defined in version 1; a flag means a feature this
        // reader doesn't understand.
        return Err(Malformed::UnknownFlags(header[5]).into());
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecoderState {
    Header,
    Frames,
    Trailer,
    Finished,
}

/// Decodes a pack incrementally, e.g. while it is being downloaded.
///
/// Feed received bytes with [`PackDecoder::push`] and drain complete frames
/// with [`PackDecoder::next_frame`] until it returns `None`. The object count
/// and the pack checksum are verified when the end record and trailer
/// arrive; [`PackDecoder::finish`] reports a pack that ended early.
pub struct PackDecoder {
    buf: Vec<u8>,
    pos: usize,
    state: DecoderState,
    hasher: blake3::Hasher,
    seen: u64,
    checksum: [u8; CHECKSUM_LEN],
    accept_abort: bool,
}

impl Default for PackDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl PackDecoder {
    /// Buffered bytes that have been consumed are released once they exceed
    /// this size (and half the buffer).
    const COMPACT_THRESHOLD: usize = 64 * 1024;

    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            pos: 0,
            state: DecoderState::Header,
            hasher: blake3::Hasher::new(),
            seen: 0,
            checksum: [0; CHECKSUM_LEN],
            accept_abort: false,
        }
    }

    /// A decoder that also accepts an abort record in place of the end
    /// record, reported as [`PackError::Aborted`].
    pub fn with_abort_records() -> Self {
        Self {
            accept_abort: true,
            ..Self::new()
        }
    }

    /// Appends received bytes.
    pub fn push(&mut self, chunk: &[u8]) {
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos >= Self::COMPACT_THRESHOLD && self.pos * 2 >= self.buf.len() {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        self.buf.extend_from_slice(chunk);
    }

    /// Returns the next complete frame, or `None` if more data is needed or
    /// the pack is finished (see [`PackDecoder::is_finished`]).
    pub fn next_frame(&mut self) -> Result<Option<OwnedFrame>, PackError> {
        loop {
            let available = &self.buf[self.pos..];
            match self.state {
                DecoderState::Header => {
                    let prefix = available.len().min(MAGIC.len());
                    if available[..prefix] != MAGIC[..prefix] {
                        return Err(PackError::BadMagic);
                    }
                    if available.len() < HEADER_LEN {
                        return Ok(None);
                    }
                    check_header(&available[..HEADER_LEN])?;
                    self.hasher.update(&available[..HEADER_LEN]);
                    self.pos += HEADER_LEN;
                    self.state = DecoderState::Frames;
                }
                DecoderState::Frames => {
                    if self.accept_abort && available.first() == Some(&ABORT_MARKER) {
                        return match parse_abort(&available[1..])? {
                            Some(err) => Err(err),
                            None => Ok(None),
                        };
                    }
                    let (record, len) = match parse_record(available) {
                        Ok(parsed) => parsed,
                        Err(PackError::Truncated) => return Ok(None),
                        Err(err) => return Err(err),
                    };
                    match record {
                        Record::Object(frame) => {
                            let frame = OwnedFrame::from(&frame);
                            self.hasher.update(&available[..len]);
                            self.pos += len;
                            self.seen += 1;
                            return Ok(Some(frame));
                        }
                        Record::End { object_count } => {
                            if object_count != self.seen {
                                return Err(PackError::CountMismatch {
                                    declared: object_count,
                                    actual: self.seen,
                                });
                            }
                            self.hasher.update(&available[..len]);
                            self.pos += len;
                            self.state = DecoderState::Trailer;
                        }
                    }
                }
                DecoderState::Trailer => {
                    if available.len() < CHECKSUM_LEN {
                        return Ok(None);
                    }
                    let checksum: [u8; CHECKSUM_LEN] = self.hasher.finalize().into();
                    if available[..CHECKSUM_LEN] != checksum {
                        return Err(PackError::ChecksumMismatch);
                    }
                    self.checksum = checksum;
                    self.pos += CHECKSUM_LEN;
                    self.state = DecoderState::Finished;
                }
                DecoderState::Finished => {
                    if !available.is_empty() {
                        return Err(Malformed::DataAfterTrailer.into());
                    }
                    return Ok(None);
                }
            }
        }
    }

    /// True once the end record and a valid trailer have been consumed.
    pub fn is_finished(&self) -> bool {
        self.state == DecoderState::Finished
    }

    /// Returns the pack checksum (hex) and object count. Fails if the pack
    /// is incomplete or followed by extra data; call after
    /// [`PackDecoder::next_frame`] returned `None`.
    pub fn finish(self) -> Result<(String, u64), PackError> {
        if self.state != DecoderState::Finished {
            return Err(PackError::Truncated);
        }
        if self.pos != self.buf.len() {
            return Err(Malformed::DataAfterTrailer.into());
        }
        Ok((hex::encode(self.checksum), self.seen))
    }
}

/// Parses the body of an abort record (after the marker byte). Returns
/// `None` if it is incomplete.
fn parse_abort(buf: &[u8]) -> Result<Option<PackError>, PackError> {
    let (len, prefix) = match varint::decode(buf) {
        Ok(decoded) => decoded,
        Err(varint::DecodeError::Truncated) => return Ok(None),
        Err(varint::DecodeError::Malformed) => return Err(Malformed::InvalidVarint.into()),
    };
    if len > MAX_ABORT_LEN {
        return Err(Malformed::AbortRecordTooLarge(len).into());
    }
    let Some(body) = buf.get(prefix..prefix + len as usize) else {
        return Ok(None);
    };
    let error = pb::Error::decode(body).map_err(Malformed::AbortRecord)?;
    Ok(Some(PackError::Aborted {
        code: error.code,
        message: error.message,
    }))
}

/// Encodes an abort record carrying `code` and `message`.
pub fn abort_record(code: &str, message: &str) -> Vec<u8> {
    let error = pb::Error {
        code: code.to_owned(),
        message: message.to_owned(),
    };
    let mut out = vec![ABORT_MARKER];
    varint::encode(error.encoded_len() as u64, &mut out);
    error
        .encode(&mut out)
        .expect("a Vec grows to fit the message");
    out
}

/// The result of [`encode_payload`].
pub struct EncodedPayload {
    pub encoding: Encoding,
    pub data: Vec<u8>,
}

/// Picks the cheapest encoding for `payload`: a zstd delta against `base`
/// (its ID and payload) when one is given and the inputs fit the delta
/// window, otherwise plain zstd, and raw if compression does not help. A
/// delta frame also carries the base ID, which counts against small deltas.
pub fn encode_payload(
    payload: &[u8],
    base: Option<(&[u8], &[u8])>,
    level: i32,
) -> Result<EncodedPayload, PackError> {
    let raw = || EncodedPayload {
        encoding: Encoding::Raw,
        data: payload.to_vec(),
    };
    if payload.len() < MIN_COMPRESS_SIZE {
        return Ok(raw());
    }
    let mut delta = None;
    if let Some((base_id, base_payload)) = base
        && !base_payload.is_empty()
        && base_payload.len() + payload.len() <= MAX_DELTA_INPUT
    {
        let data = compress_delta(payload, base_payload, level)?;
        if data.len() < payload.len() {
            if payload.len() > DELTA_COMPARE_MAX {
                return Ok(EncodedPayload {
                    encoding: Encoding::ZstdDelta,
                    data,
                });
            }
            let cost = data.len() + varint::encoded_len(base_id.len() as u64) + base_id.len();
            delta = Some((data, cost));
        }
    }
    let mut data = Vec::with_capacity(zstd_safe::compress_bound(payload.len()));
    zstd_safe::compress(&mut data, payload, level).map_err(compress_err)?;
    if let Some((delta, cost)) = delta
        && cost < data.len().min(payload.len())
    {
        Ok(EncodedPayload {
            encoding: Encoding::ZstdDelta,
            data: delta,
        })
    } else if data.len() < payload.len() {
        Ok(EncodedPayload {
            encoding: Encoding::Zstd,
            data,
        })
    } else {
        Ok(raw())
    }
}

fn window_log_for(len: usize) -> u32 {
    let bits = usize::BITS - len.saturating_sub(1).leading_zeros();
    bits.clamp(10, MAX_WINDOW_LOG)
}

fn compress_err(code: usize) -> PackError {
    PackError::Compress(zstd_safe::get_error_name(code))
}

fn decompress_err(code: usize) -> PayloadError {
    PayloadError::Zstd(zstd_safe::get_error_name(code))
}

/// A decompression context with the window limit every receiver applies.
fn window_limited_dctx<'a>() -> Result<zstd_safe::DCtx<'a>, PayloadError> {
    let mut dctx = zstd_safe::DCtx::create();
    dctx.set_parameter(zstd_safe::DParameter::WindowLogMax(MAX_WINDOW_LOG))
        .map_err(decompress_err)?;
    Ok(dctx)
}

/// Compresses `payload` using `base` as a raw-content prefix dictionary.
fn compress_delta(payload: &[u8], base: &[u8], level: i32) -> Result<Vec<u8>, PackError> {
    let mut cctx = zstd_safe::CCtx::create();
    cctx.set_parameter(zstd_safe::CParameter::CompressionLevel(level))
        .map_err(compress_err)?;
    cctx.set_parameter(zstd_safe::CParameter::WindowLog(window_log_for(
        base.len() + payload.len(),
    )))
    .map_err(compress_err)?;
    cctx.set_parameter(zstd_safe::CParameter::ChecksumFlag(true))
        .map_err(compress_err)?;
    cctx.ref_prefix(base).map_err(compress_err)?;
    let mut out = Vec::with_capacity(zstd_safe::compress_bound(payload.len()));
    cctx.compress2(&mut out, payload).map_err(compress_err)?;
    Ok(out)
}

/// Checks the start of a zstd frame (RFC 8878, section 3.1.1.1), of which 18 bytes are enough: it
/// is not a skippable frame, and its window has at most 2^[`MAX_WINDOW_LOG`] bytes. zstd applies
/// that limit only when it decompresses piece by piece, so another reader could fail where this
/// one doesn't.
pub fn check_zstd_start(data: &[u8]) -> Result<(), PayloadError> {
    // Skippable frames carry no content: magic 0x184D2A50..=0x184D2A5F.
    if data.len() >= 4 && data[0] & 0xf0 == 0x50 && data[1..4] == [0x2a, 0x4d, 0x18] {
        return Err(PayloadError::SkippableFrame);
    }
    let Some(&descriptor) = data.get(4) else {
        return Err(PayloadError::TruncatedFrame);
    };
    let single_segment = descriptor & 0x20 != 0;
    let window = if single_segment {
        // The window is the whole content, whose size follows the dictionary ID.
        let start = 5 + [0, 1, 2, 4][usize::from(descriptor & 3)];
        let len = 1 << (descriptor >> 6);
        let field = data
            .get(start..start + len)
            .ok_or(PayloadError::TruncatedFrame)?;
        let mut size = [0; 8];
        size[..len].copy_from_slice(field);
        // Two bytes count from 256.
        u64::from_le_bytes(size).saturating_add(if len == 2 { 256 } else { 0 })
    } else {
        let window = *data.get(5).ok_or(PayloadError::TruncatedFrame)?;
        let base = 1u64 << (10 + (window >> 3));
        base + base / 8 * u64::from(window & 7)
    };
    if window > 1 << MAX_WINDOW_LOG {
        return Err(PayloadError::WindowTooLarge);
    }
    Ok(())
}

/// Decompresses exactly one zstd frame of at most `size` bytes, with a
/// window of at most 2^[`MAX_WINDOW_LOG`] and an optional raw-content
/// prefix.
fn decompress(data: &[u8], size: usize, prefix: Option<&[u8]>) -> Result<Vec<u8>, PayloadError> {
    let frame_len = zstd_safe::find_frame_compressed_size(data).map_err(decompress_err)?;
    if frame_len != data.len() {
        return Err(PayloadError::NotOneFrame);
    }
    check_zstd_start(data)?;
    let mut dctx = window_limited_dctx()?;
    if let Some(prefix) = prefix {
        dctx.ref_prefix(prefix).map_err(decompress_err)?;
    }
    let mut out = Vec::with_capacity(size);
    let mut input = zstd_safe::InBuffer::around(data);
    let mut output = zstd_safe::OutBuffer::around(&mut out);
    loop {
        let before = (input.pos(), output.pos());
        if dctx
            .decompress_stream(&mut output, &mut input)
            .map_err(decompress_err)?
            == 0
        {
            return Ok(out);
        }
        if (input.pos(), output.pos()) == before {
            return Err(if output.pos() >= size {
                PayloadError::TooLong
            } else {
                PayloadError::TruncatedFrame
            });
        }
    }
}

/// Decodes the first bytes of the payload of a `zstd` frame from its `data` as the data arrives,
/// and no more: a reader that needs only the head of a large object decodes only that.
pub struct ZstdHead {
    dctx: zstd_safe::DCtx<'static>,
    out: Vec<u8>,
    pos: usize,
}

impl ZstdHead {
    /// A decoder of at most `limit` bytes, with the window limit of [`Frame::decode`].
    pub fn new(limit: usize) -> Result<Self, PayloadError> {
        Ok(Self {
            dctx: window_limited_dctx()?,
            out: vec![0; limit],
            pos: 0,
        })
    }

    /// Decodes the next bytes of `data`. Returns `true` once the head is complete: `limit`
    /// bytes are decoded or the zstd frame ended.
    pub fn feed(&mut self, data: &[u8]) -> Result<bool, PayloadError> {
        let mut input = zstd_safe::InBuffer::around(data);
        loop {
            if self.pos == self.out.len() {
                return Ok(true);
            }
            let mut output = zstd_safe::OutBuffer::around_pos(&mut self.out[..], self.pos);
            let remaining = self
                .dctx
                .decompress_stream(&mut output, &mut input)
                .map_err(decompress_err)?;
            self.pos = output.pos();
            if remaining == 0 {
                return Ok(true);
            }
            // Output room left means that zstd took all of the input it could use.
            if self.pos < self.out.len() {
                return Ok(false);
            }
        }
    }

    /// The decoded bytes.
    pub fn into_bytes(mut self) -> Vec<u8> {
        self.out.truncate(self.pos);
        self.out
    }
}

/// Decodes the payload of a `zstd` frame piece by piece, for a reader that must not hold all of a
/// large object.
pub struct ZstdPieces {
    dctx: zstd_safe::DCtx<'static>,
    finished: bool,
}

impl ZstdPieces {
    /// A decoder with the window limit of [`Frame::decode`].
    pub fn new() -> Result<Self, PayloadError> {
        Ok(Self {
            dctx: window_limited_dctx()?,
            finished: false,
        })
    }

    /// Whether the zstd frame has ended. More data is none of it.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Decodes on from `data`, the next bytes of the frame, until they end or `size` bytes are
    /// decoded. Returns the decoded bytes, and how many of `data` it took. After a
    /// piece of `size` bytes, there can be more to decode without more data.
    pub fn decode(&mut self, data: &[u8], size: usize) -> Result<(Vec<u8>, usize), PayloadError> {
        let mut piece = Vec::with_capacity(size);
        let mut input = zstd_safe::InBuffer::around(data);
        let mut output = zstd_safe::OutBuffer::around(&mut piece);
        loop {
            if self.finished {
                break;
            }
            let before = (input.pos(), output.pos());
            let left = self
                .dctx
                .decompress_stream(&mut output, &mut input)
                .map_err(decompress_err)?;
            self.finished = left == 0;
            if output.pos() >= size || (input.pos(), output.pos()) == before {
                break;
            }
        }
        let taken = input.pos();
        Ok((piece, taken))
    }
}

/// An owned copy of a frame, for callers that need to keep frames around.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedFrame {
    pub kind: ObjectKind,
    pub encoding: Encoding,
    pub id: Bytes,
    pub base: Option<Bytes>,
    pub size: u64,
    pub data: Bytes,
}

impl From<&Frame<'_>> for OwnedFrame {
    fn from(frame: &Frame<'_>) -> Self {
        Self {
            kind: frame.kind,
            encoding: frame.encoding,
            id: Bytes::copy_from_slice(frame.id),
            base: frame.base.map(Bytes::copy_from_slice),
            size: frame.size,
            data: Bytes::copy_from_slice(frame.data),
        }
    }
}

impl OwnedFrame {
    /// Decodes this frame's payload; see [`Frame::decode`].
    pub fn decode(&self, base_payload: Option<&[u8]>, max_size: u64) -> Result<Vec<u8>, PackError> {
        let frame = Frame {
            kind: self.kind,
            encoding: self.encoding,
            id: &self.id,
            base: self.base.as_deref(),
            size: self.size,
            data: &self.data,
        };
        frame.decode(base_payload, max_size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| b"abcdefghij klmnopqrstuvwxyz\n"[(i * 7 + seed as usize) % 28])
            .collect()
    }

    #[test]
    fn frame_headers_parse_without_data_and_heads_decode_in_pieces() {
        let payload = text(200_000, 3);
        let data = zstd::bulk::compress(&payload, 3).unwrap();
        let id = [9; 20];
        let frame = Frame {
            kind: ObjectKind::File,
            encoding: Encoding::Zstd,
            id: &id,
            base: None,
            size: payload.len() as u64,
            data: &data,
        };
        let mut encoded = Vec::new();
        frame.write_to(&mut encoded);
        let header_len = max_frame_header_len(id.len());
        let header = parse_frame_header(&encoded[..header_len]).unwrap();
        assert_eq!(
            (header.kind, header.encoding, header.id, header.size),
            (
                ObjectKind::File,
                Encoding::Zstd,
                &id[..],
                payload.len() as u64
            )
        );
        assert_eq!(header.data_len, data.len() as u64);
        assert_eq!(&encoded[header.len..], &data[..]);
        assert!(matches!(
            parse_frame_header(&encoded[..3]),
            Err(PackError::Truncated)
        ));

        let mut head = ZstdHead::new(1000).unwrap();
        let mut done = false;
        for chunk in data.chunks(7) {
            done = head.feed(chunk).unwrap();
            if done {
                break;
            }
        }
        assert!(done);
        assert_eq!(head.into_bytes(), &payload[..1000]);
        // A head longer than the payload ends with the frame.
        let mut head = ZstdHead::new(payload.len() + 10).unwrap();
        assert!(head.feed(&data).unwrap());
        assert_eq!(head.into_bytes(), payload);
    }

    /// The decoders of old formats are only compiled if some crate of the program asks for them.
    #[test]
    fn a_frame_of_zstd_0_7_is_refused() {
        let frame = [
            &[0x27, 0xb5, 0x2f, 0xfd, 0x20, 5, 0x40, 0, 5],
            &b"hello"[..],
            &[0xc0, 0, 0],
        ];
        let frame = frame.concat();
        assert!(decompress(&frame, 5, None).is_err());
        assert!(zstd::decode_all(&frame[..]).is_err());
    }

    #[test]
    fn pack_roundtrip() {
        let small = b"hi".to_vec();
        let big = text(10_000, 1);
        let mut edited = big.clone();
        edited[5_000..5_010].copy_from_slice(b"0123456789");

        let mut writer = PackWriter::new();
        writer
            .push_object(ObjectKind::File, &[1; 20], &small, None, 3)
            .unwrap();
        writer
            .push_object(ObjectKind::File, &[2; 20], &big, None, 3)
            .unwrap();
        writer
            .push_object(
                ObjectKind::File,
                &[3; 20],
                &edited,
                Some((&[2; 20], &big)),
                3,
            )
            .unwrap();
        let (pack, checksum) = writer.finish_to_vec();

        let mut reader = PackReader::new(&pack).unwrap();
        assert_eq!(reader.checksum(), checksum);
        let f1 = reader.next_frame().unwrap().unwrap().frame;
        assert_eq!(f1.encoding, Encoding::Raw);
        assert_eq!(f1.decode(None, u64::MAX).unwrap(), small);
        let f2 = reader.next_frame().unwrap().unwrap().frame;
        assert_eq!(f2.encoding, Encoding::Zstd);
        let f2_payload = f2.decode(None, u64::MAX).unwrap();
        assert_eq!(f2_payload, big);
        let f3 = reader.next_frame().unwrap().unwrap().frame;
        assert_eq!(f3.encoding, Encoding::ZstdDelta);
        assert_eq!(f3.base, Some(&[2u8; 20][..]));
        assert!(f3.data.len() < 100, "delta is {} bytes", f3.data.len());
        assert_eq!(f3.decode(Some(&f2_payload), u64::MAX).unwrap(), edited);
        assert!(reader.next_frame().unwrap().is_none());
    }

    #[test]
    fn streaming_writer_matches_buffered() {
        let payload = text(5_000, 3);
        let mut a = PackWriter::new();
        let mut b = PackWriter::new();
        let mut streamed = Vec::new();
        for i in 0..10u8 {
            a.push_object(ObjectKind::File, &[i; 20], &payload, None, 3)
                .unwrap();
            b.push_object(ObjectKind::File, &[i; 20], &payload, None, 3)
                .unwrap();
            streamed.extend(b.take_buffered());
        }
        let (whole, sum_a) = a.finish_to_vec();
        let (rest, sum_b) = b.finish();
        streamed.extend(rest);
        assert_eq!(whole, streamed);
        assert_eq!(sum_a, sum_b);
    }

    #[test]
    fn detects_corruption() {
        let mut writer = PackWriter::new();
        writer
            .push_object(ObjectKind::Tree, &[9; 20], &text(1_000, 0), None, 3)
            .unwrap();
        let (mut pack, _) = writer.finish_to_vec();
        pack[20] ^= 0xff;
        assert!(matches!(
            PackReader::new(&pack),
            Err(PackError::ChecksumMismatch)
        ));
        assert!(matches!(
            PackReader::new(b"GIT!xxxx"),
            Err(PackError::BadMagic)
        ));
    }

    #[test]
    fn delta_with_wrong_base_fails() {
        let base = text(4_000, 1);
        let other = text(4_000, 2);
        let mut target = base.clone();
        target.extend_from_slice(b"appended line\n");
        let delta = compress_delta(&target, &base, 3).unwrap();
        let frame = Frame {
            kind: ObjectKind::File,
            encoding: Encoding::ZstdDelta,
            id: &[1; 20],
            base: Some(&[2; 20]),
            size: target.len() as u64,
            data: &delta,
        };
        let result = frame.decode(Some(&other), u64::MAX);
        assert!(result.is_err() || result.unwrap() != target);
    }

    #[test]
    fn size_limit_is_enforced() {
        let frame = Frame {
            kind: ObjectKind::File,
            encoding: Encoding::Raw,
            id: &[1; 20],
            base: None,
            size: 3,
            data: b"abc",
        };
        let err = frame.decode(None, 2).unwrap_err();
        assert!(matches!(err, PackError::TooLarge { .. }));
    }

    /// A fixed pack. If this test fails, the wire format changed.
    #[test]
    fn golden_pack() {
        let mut writer = PackWriter::new();
        writer.push_frame(&Frame {
            kind: ObjectKind::Symlink,
            encoding: Encoding::Raw,
            id: &[0xab; 20],
            base: None,
            size: 9,
            data: b"README.md",
        });
        let (pack, checksum) = writer.finish_to_vec();
        let body = "5348504b01000000\
                    0400\
                    14abababababababababababababababababababab\
                    09\
                    09524541444d452e6d64\
                    0001";
        assert_eq!(
            hex::encode(&pack[..pack.len() - CHECKSUM_LEN]),
            body.replace(' ', "")
        );
        assert_eq!(
            hex::encode(checksum),
            "7df827e726d9cad722b3abb24f949ec24e674d41031f3153e83adf38a5317283"
        );
        assert_eq!(&pack[pack.len() - CHECKSUM_LEN..], &checksum);
    }

    #[test]
    fn single_frame_parse() {
        let frame = Frame {
            kind: ObjectKind::Symlink,
            encoding: Encoding::Raw,
            id: &[7; 20],
            base: None,
            size: 3,
            data: b"a/b",
        };
        let mut buf = Vec::new();
        frame.write_to(&mut buf);
        assert_eq!(buf.len(), frame.encoded_len());
        assert_eq!(parse_single_frame(&buf).unwrap(), frame);
    }

    fn sample_pack() -> Vec<u8> {
        let big = text(10_000, 1);
        let mut edited = big.clone();
        edited[5_000..5_010].copy_from_slice(b"0123456789");
        let mut writer = PackWriter::new();
        writer
            .push_object(ObjectKind::File, &[1; 20], b"hi", None, 3)
            .unwrap();
        writer
            .push_object(ObjectKind::Tree, &[2; 20], &big, None, 3)
            .unwrap();
        writer
            .push_object(
                ObjectKind::Tree,
                &[3; 20],
                &edited,
                Some((&[2; 20], &big)),
                3,
            )
            .unwrap();
        writer
            .push_object(ObjectKind::Commit, &[4; 20], &[], None, 3)
            .unwrap();
        writer.finish_to_vec().0
    }

    fn reader_frames(pack: &[u8]) -> Vec<OwnedFrame> {
        let mut reader = PackReader::new(pack).unwrap();
        let mut frames = Vec::new();
        while let Some(located) = reader.next_frame().unwrap() {
            frames.push(OwnedFrame::from(&located.frame));
        }
        frames
    }

    /// Feeds `pack` in chunks of `chunk` bytes and drains frames after each.
    fn decode_in_chunks(
        pack: &[u8],
        chunk: usize,
    ) -> Result<(Vec<OwnedFrame>, String, u64), PackError> {
        let mut decoder = PackDecoder::new();
        let mut frames = Vec::new();
        for piece in pack.chunks(chunk) {
            decoder.push(piece);
            while let Some(frame) = decoder.next_frame()? {
                frames.push(frame);
            }
        }
        let (checksum, count) = decoder.finish()?;
        Ok((frames, checksum, count))
    }

    #[test]
    fn decoder_matches_reader() {
        let pack = sample_pack();
        let expected = reader_frames(&pack);
        let checksum = hex::encode(PackReader::new(&pack).unwrap().checksum());
        for chunk in [1, 2, 7, 64, 4096, pack.len()] {
            let (frames, decoded_checksum, count) = decode_in_chunks(&pack, chunk).unwrap();
            assert_eq!(frames, expected, "chunk size {chunk}");
            assert_eq!(decoded_checksum, checksum);
            assert_eq!(count, 4);
        }
        let (frames, _, _) = decode_in_chunks(&pack, 1).unwrap();
        let base = frames[1].decode(None, u64::MAX).unwrap();
        let edited = frames[2].decode(Some(&base), u64::MAX).unwrap();
        assert_eq!(edited.len(), 10_000);
    }

    #[test]
    fn decoder_reports_finish_state() {
        let pack = sample_pack();
        let mut decoder = PackDecoder::default();
        decoder.push(&pack);
        let mut count = 0;
        while decoder.next_frame().unwrap().is_some() {
            count += 1;
        }
        assert_eq!(count, 4);
        assert!(decoder.is_finished());
        // Further calls keep returning `None`.
        assert!(decoder.next_frame().unwrap().is_none());
        assert!(decoder.finish().is_ok());
    }

    #[test]
    fn decoder_rejects_truncated_streams() {
        let pack = sample_pack();
        for len in 0..pack.len() {
            let mut decoder = PackDecoder::new();
            decoder.push(&pack[..len]);
            while let Some(_frame) = decoder.next_frame().unwrap() {}
            assert!(!decoder.is_finished(), "{len}");
            assert!(
                matches!(decoder.finish(), Err(PackError::Truncated)),
                "{len}"
            );
        }
    }

    #[test]
    fn decoder_rejects_bad_streams() {
        let pack = sample_pack();

        let mut corrupt = pack.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 1;
        assert!(matches!(
            decode_in_chunks(&corrupt, 3),
            Err(PackError::ChecksumMismatch)
        ));

        let mut trailing = pack.clone();
        trailing.push(0);
        assert!(matches!(
            decode_in_chunks(&trailing, 5),
            Err(PackError::Malformed(Malformed::DataAfterTrailer))
        ));

        let mut decoder = PackDecoder::new();
        decoder.push(b"GI");
        assert!(matches!(decoder.next_frame(), Err(PackError::BadMagic)));

        let mut version = pack.clone();
        version[4] = 9;
        assert!(matches!(
            decode_in_chunks(&version, 1),
            Err(PackError::UnsupportedVersion(9))
        ));

        // An end record declaring the wrong count.
        let mut writer = PackWriter::new();
        writer
            .push_object(ObjectKind::File, &[1; 20], b"x", None, 3)
            .unwrap();
        let (mut miscounted, _) = writer.finish_to_vec();
        let count_pos = miscounted.len() - CHECKSUM_LEN - 1;
        miscounted[count_pos] = 2;
        assert!(matches!(
            decode_in_chunks(&miscounted, 1),
            Err(PackError::CountMismatch {
                declared: 2,
                actual: 1
            })
        ));
    }
}
