//! The `git` object format.
//!
//! Every object payload is the body of a Git object (the bytes Git hashes
//! after its `"<type> <len>\0"` header), and every object ID is the Git
//! object ID. jj metadata is derived from raw commits exactly like jj-lib's
//! Git backend derives it (`commit_from_git_without_root_parent`):
//!
//! * `parents`: the `parent` headers, or the root commit if there are none.
//! * `root_tree`: the `jj:trees` header (space-separated hex tree IDs, an odd
//!   number of at least 3), else the `tree` header. When `jj:trees` is
//!   present and the `tree` header is not one of its terms, that tree (the
//!   synthesized `.jjconflict-*` tree) is reported in `extra_trees`.
//! * `conflict_labels`: the `jj:conflict-labels` header split into lines.
//! * `change_id`: the reverse-hex `change-id` header, else
//!   [`synthetic_change_id`].
//! * `description`: the message, lossily decoded as UTF-8.
//! * `author`/`committer`: names and emails without the white space around
//!   them; `JJ_EMPTY_STRING` stands for an empty one.
//! * `signed`: a `gpgsig` or `gpgsig-sha256` header is present.
//!
//! Unknown headers are ignored; they survive transfer because payloads are
//! raw objects.
//!
//! [`encode_tree`] and [`encode_commit`] write trees and commits the way
//! jj-lib 0.44's Git backend writes them (`write_tree`, `write_commit`), and
//! [`commit_signature`] extracts a commit's signature like its `SecureSig`.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::str::Utf8Chunk;

use bytes::Bytes;
use sha1::Digest as _;
use thiserror::Error;

use crate::ids::ObjectKind;
use crate::ids::is_valid_term_count;
use crate::pb;
use crate::pb::tree_entry::Value;

/// Name of the object format implemented by this module.
pub const FORMAT_NAME: &str = "git";

/// The largest commit that a server accepts. It keeps every commit decoded in memory.
pub const MAX_COMMIT_SIZE: u64 = 4 << 20;

/// The largest tree that a server accepts: a folder of about 800,000 files. It decodes a tree as a
/// whole, which takes a few times its size.
pub const MAX_TREE_SIZE: u64 = 32 << 20;

/// The largest symlink target that a server accepts.
pub const MAX_SYMLINK_SIZE: u64 = 1 << 20;

const JJ_TREES_HEADER: &[u8] = b"jj:trees";
const JJ_CONFLICT_LABELS_HEADER: &[u8] = b"jj:conflict-labels";
const CHANGE_ID_HEADER: &[u8] = b"change-id";
const EMPTY_STRING_PLACEHOLDER: &[u8] = b"JJ_EMPTY_STRING";

/// Git tree entry modes as jj's Git backend (through gitoxide) writes them.
const MODE_FILE: &[u8] = b"100644";
const MODE_EXECUTABLE: &[u8] = b"100755";
const MODE_SYMLINK: &[u8] = b"120000";
const MODE_TREE: &[u8] = b"40000";
const MODE_SUBMODULE: &[u8] = b"160000";
/// Non-canonical modes that Git still reads as a file and a tree.
const MODE_FILE_GROUP_WRITABLE: &[u8] = b"100664";
const MODE_TREE_ZERO_PADDED: &[u8] = b"040000";

/// [`object_id`] was asked for an ID length other than SHA-1's.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
#[error("unsupported object id length {0}")]
pub struct UnsupportedIdLength(pub usize);

/// Why [`decode_tree`] rejected a tree.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum DecodeTreeError {
    #[error("truncated tree entry mode")]
    TruncatedMode,
    #[error("truncated tree entry name")]
    TruncatedName,
    #[error("truncated tree entry id")]
    TruncatedId,
    #[error("tree entry name {0:?} is not valid UTF-8")]
    NameNotUtf8(Vec<u8>),
    #[error("invalid tree entry name {0:?}")]
    InvalidName(String),
    #[error("tree entry {name:?} has unsupported mode {mode:?}")]
    UnsupportedMode { name: String, mode: String },
    #[error("tree entries are not sorted at {0:?}")]
    NotSorted(String),
    #[error("duplicate tree entry {0:?}")]
    Duplicate(String),
}

/// Why [`encode_tree`] rejected a tree.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum EncodeTreeError {
    #[error("invalid tree entry name {0:?}")]
    InvalidName(String),
    #[error("tree entry {0:?} has no value")]
    MissingValue(String),
    #[error("duplicate tree entry {0:?}")]
    Duplicate(String),
    #[error("tree entry id has {0} bytes")]
    UnsupportedIdLength(usize),
    #[error("tree entry {name:?} has a {len}-byte id, expected {expected}")]
    MixedIdLengths {
        name: String,
        len: usize,
        expected: usize,
    },
}

/// Why [`decode_commit`] or [`commit_signature`] rejected a commit.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum DecodeCommitError {
    #[error("commit id has {len} bytes, expected {expected}")]
    IdLength { len: usize, expected: usize },
    #[error("change id length {change_id_len} exceeds object id length {id_len}")]
    ChangeIdTooLong { change_id_len: usize, id_len: usize },
    #[error("truncated commit header")]
    TruncatedHeader,
    #[error("no empty line after the commit headers")]
    MissingSeparator,
    #[error("malformed commit header line {0:?}")]
    MalformedHeaderLine(String),
    #[error("expected {expected:?} header, found {found:?}")]
    UnexpectedHeader {
        expected: &'static str,
        found: String,
    },
    #[error("missing {0:?} header")]
    MissingHeader(&'static str),
    #[error("malformed tree header")]
    MalformedTree,
    #[error("malformed parent header")]
    MalformedParent,
    #[error("the encoding header has several lines")]
    MalformedEncoding,
    #[error("the root commit is named as a parent")]
    RootParent,
    #[error("malformed signature {value:?}: {reason}")]
    MalformedSignature { value: String, reason: &'static str },
    #[error("signature {0:?} has a timestamp out of range")]
    TimestampOutOfRange(String),
    #[error("invalid jj:trees header")]
    InvalidJjTrees,
    #[error("jj:trees header has {0} terms")]
    JjTreesTermCount(usize),
    #[error("jj:conflict-labels header is not valid UTF-8")]
    ConflictLabelsNotUtf8,
    #[error("jj:conflict-labels header has {0} labels")]
    ConflictLabelsEvenCount(usize),
    #[error("jj:conflict-labels header has {labels} labels for {trees} trees")]
    ConflictLabelsMismatch { labels: usize, trees: usize },
}

/// Why [`encode_commit`] rejected a commit.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum EncodeCommitError {
    #[error("root tree has {0} terms")]
    RootTreeTermCount(usize),
    #[error("{what} id has {len} bytes, expected {expected}")]
    IdLength {
        what: &'static str,
        len: usize,
        expected: usize,
    },
    #[error(transparent)]
    UnsupportedIdLength(#[from] UnsupportedIdLength),
    #[error("conflicted commit needs its first tree")]
    MissingFirstTree,
    #[error(transparent)]
    Tree(#[from] EncodeTreeError),
    #[error("cannot write a commit with no parents")]
    NoParents,
    #[error("the root commit cannot be a parent of a merge commit")]
    RootParentOfMerge,
    #[error("{labels} conflict labels for {trees} trees")]
    ConflictLabelsMismatch { labels: usize, trees: usize },
    #[error("conflict labels cannot contain newlines")]
    NewlineInConflictLabel,
    #[error("missing {0}")]
    MissingSignature(&'static str),
    #[error("{what} name or email {value:?} contains '<', '>' or a newline")]
    InvalidIdentity { what: &'static str, value: String },
    #[error("{0} time zone offset out of range")]
    TzOffsetOutOfRange(&'static str),
}

/// The Git object type that stores objects of `kind`.
fn git_type(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Commit => "commit",
        ObjectKind::Tree => "tree",
        ObjectKind::File | ObjectKind::Symlink => "blob",
    }
}

/// Computes the Git object ID of `payload` stored as `kind`. Only SHA-1
/// (`id_len` 20) is supported.
pub fn object_id(
    kind: ObjectKind,
    payload: &[u8],
    id_len: usize,
) -> Result<Vec<u8>, UnsupportedIdLength> {
    if id_len != 20 {
        return Err(UnsupportedIdLength(id_len));
    }
    let mut hasher = ObjectHasher::new(kind, payload.len() as u64);
    hasher.update(payload);
    Ok(hasher.finish().to_vec())
}

/// Computes the Git object ID of a payload that arrives in pieces.
pub struct ObjectHasher(sha1::Sha1);

impl ObjectHasher {
    /// For a payload of `size` bytes stored as `kind`.
    pub fn new(kind: ObjectKind, size: u64) -> Self {
        let mut hasher = sha1::Sha1::new();
        hasher.update(format!("{} {size}\0", git_type(kind)).as_bytes());
        Self(hasher)
    }

    pub fn update(&mut self, piece: &[u8]) {
        self.0.update(piece);
    }

    pub fn finish(self) -> [u8; 20] {
        self.0.finalize().into()
    }
}

/// Compares two tree entry names in Git order: byte-wise, with tree names
/// compared as if they ended in `/`.
pub fn git_name_cmp(a: &[u8], a_is_tree: bool, b: &[u8], b_is_tree: bool) -> Ordering {
    let common = a.len().min(b.len());
    match a[..common].cmp(&b[..common]) {
        Ordering::Equal => {}
        ordering => return ordering,
    }
    let next = |name: &[u8], is_tree: bool| match name.get(common) {
        Some(&byte) => Some(byte),
        None if is_tree => Some(b'/'),
        None => None,
    };
    next(a, a_is_tree).cmp(&next(b, b_is_tree))
}

/// True if the entry's value is a tree.
pub(crate) fn is_tree_entry(entry: &pb::TreeEntry) -> bool {
    matches!(entry.value, Some(Value::TreeId(_)))
}

/// Whether Git accepts `name` as a tree entry name.
fn is_valid_entry_name(name: &str) -> bool {
    !(name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']))
}

/// Decodes a raw Git tree body.
///
/// Entries keep the payload's (Git) order. Unsorted or duplicate entries,
/// unknown modes, and names that are empty, `.`, `..`, contain `/` or are not
/// valid UTF-8 are rejected.
pub fn decode_tree(payload: &[u8], id_len: usize) -> Result<pb::Tree, DecodeTreeError> {
    let mut entries = Vec::new();
    let mut names: HashSet<&[u8]> = HashSet::new();
    let mut previous: Option<(&[u8], bool)> = None;
    let mut rest = payload;
    while !rest.is_empty() {
        let space = rest
            .iter()
            .position(|&b| b == b' ')
            .ok_or(DecodeTreeError::TruncatedMode)?;
        let mode = &rest[..space];
        rest = &rest[space + 1..];
        let nul = rest
            .iter()
            .position(|&b| b == 0)
            .ok_or(DecodeTreeError::TruncatedName)?;
        let name_bytes = &rest[..nul];
        rest = &rest[nul + 1..];
        if rest.len() < id_len {
            return Err(DecodeTreeError::TruncatedId);
        }
        let id = Bytes::copy_from_slice(&rest[..id_len]);
        rest = &rest[id_len..];

        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| DecodeTreeError::NameNotUtf8(name_bytes.to_vec()))?;
        if !is_valid_entry_name(name) {
            return Err(DecodeTreeError::InvalidName(name.to_owned()));
        }
        let value = match mode {
            MODE_FILE | MODE_FILE_GROUP_WRITABLE => Value::File(pb::File {
                id,
                executable: false,
            }),
            MODE_EXECUTABLE => Value::File(pb::File {
                id,
                executable: true,
            }),
            MODE_SYMLINK => Value::SymlinkId(id),
            MODE_TREE | MODE_TREE_ZERO_PADDED => Value::TreeId(id),
            MODE_SUBMODULE => Value::SubmoduleId(id),
            _ => {
                return Err(DecodeTreeError::UnsupportedMode {
                    name: name.to_owned(),
                    mode: String::from_utf8_lossy(mode).into_owned(),
                });
            }
        };
        let is_tree = matches!(value, Value::TreeId(_));
        if let Some((prev_name, prev_is_tree)) = previous
            && git_name_cmp(prev_name, prev_is_tree, name_bytes, is_tree) != Ordering::Less
        {
            return Err(DecodeTreeError::NotSorted(name.to_owned()));
        }
        if !names.insert(name_bytes) {
            return Err(DecodeTreeError::Duplicate(name.to_owned()));
        }
        previous = Some((name_bytes, is_tree));
        entries.push(pb::TreeEntry {
            name: name.to_owned(),
            value: Some(value),
        });
    }
    Ok(pb::Tree { entries })
}

/// One commit header with continuation lines folded in the way gitoxide
/// folds them: a single-line value excludes the newline, a multi-line value
/// keeps every line terminator.
struct Header<'a> {
    name: &'a [u8],
    value: Cow<'a, [u8]>,
    multi_line: bool,
    /// The header's bytes in the payload, including the final newline.
    range: std::ops::Range<usize>,
}

/// Splits a raw commit into headers and message; no message if there is no empty line before it.
fn split_commit(payload: &[u8]) -> Result<(Vec<Header<'_>>, Option<&[u8]>), DecodeCommitError> {
    let mut headers = Vec::new();
    let mut pos = 0;
    loop {
        if pos == payload.len() {
            return Ok((headers, None));
        }
        if payload[pos] == b'\n' {
            return Ok((headers, Some(&payload[pos + 1..])));
        }
        let line_end = |from: usize| {
            payload[from..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|n| from + n)
                .ok_or(DecodeCommitError::TruncatedHeader)
        };
        let start = pos;
        let end = line_end(pos)?;
        let line = &payload[pos..end];
        let name_len = line
            .iter()
            .position(|&b| b == b' ')
            .filter(|&n| n > 0)
            .ok_or_else(|| {
                DecodeCommitError::MalformedHeaderLine(String::from_utf8_lossy(line).into_owned())
            })?;
        let name = &line[..name_len];
        let first = &payload[pos + name_len + 1..end];
        pos = end + 1;
        if payload.get(pos) != Some(&b' ') {
            headers.push(Header {
                name,
                value: Cow::Borrowed(first),
                multi_line: false,
                range: start..pos,
            });
            continue;
        }
        let mut value = first.to_vec();
        value.push(b'\n');
        while payload.get(pos) == Some(&b' ') {
            let end = line_end(pos)?;
            value.extend_from_slice(&payload[pos + 1..=end]);
            pos = end + 1;
        }
        headers.push(Header {
            name,
            value: Cow::Owned(value),
            multi_line: true,
            range: start..pos,
        });
    }
}

/// Decodes an object ID written the way Git headers and the Git protocol
/// write it: exactly `2 * id_len` lower-case hex digits.
pub fn decode_object_id(hex: &[u8], id_len: usize) -> Option<Bytes> {
    if hex.len() != 2 * id_len || hex.iter().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    decode_hex(hex)
}

/// Decodes hex into exactly as many bytes as there are: a `Vec` that grew takes twice the memory.
fn decode_hex(hex: &[u8]) -> Option<Bytes> {
    let mut bytes = vec![0; hex.len() / 2];
    hex::decode_to_slice(hex, &mut bytes).ok()?;
    Some(bytes.into())
}

/// Decodes jj's "reverse hex" (digits `z` to `k` for 0 to 15, either case),
/// as used by the `change-id` header. Returns `None` for odd lengths and
/// invalid digits.
pub(crate) fn decode_reverse_hex(text: &[u8]) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let digit = |b: u8| match b {
        b'k'..=b'z' => Some(b'z' - b),
        b'K'..=b'Z' => Some(b'Z' - b),
        _ => None,
    };
    text.chunks_exact(2)
        .map(|pair| Some(digit(pair[0])? << 4 | digit(pair[1])?))
        .collect()
}

/// The change ID jj assigns to a Git commit without a `change-id` header:
/// the last `change_id_len` bytes of the commit ID in reverse order, each
/// with its bits reversed. Uses the whole ID if it is shorter.
pub fn synthetic_change_id(commit_id: &[u8], change_id_len: usize) -> Vec<u8> {
    commit_id[commit_id.len().saturating_sub(change_id_len)..]
        .iter()
        .rev()
        .map(|b| b.reverse_bits())
        .collect()
}

/// Parses a Git timestamp (`<seconds> <±hhmm>`) like gitoxide's
/// `parse_header`. Returns `(seconds, offset_seconds)`.
fn parse_time(time: &str) -> Option<(i64, i32)> {
    fn parse_offset(offset: &str) -> Option<i32> {
        if offset.len() != 5 && offset.len() != 7 {
            return None;
        }
        let negative = match offset.get(..1)? {
            "-" => true,
            "+" => false,
            _ => return None,
        };
        if offset
            .as_bytes()
            .get(1)
            .is_some_and(|b| !b.is_ascii_digit())
        {
            return None;
        }
        let hours: i32 = offset.get(1..3)?.parse().ok()?;
        let minutes: i32 = offset.get(3..5)?.parse().ok()?;
        let seconds: i32 = if offset.len() == 7 {
            offset.get(5..7)?.parse().ok()?
        } else {
            0
        };
        let total = hours * 3600 + minutes * 60 + seconds;
        Some(if negative { -total } else { total })
    }

    let mut split = time.split_whitespace();
    let seconds = split.next()?;
    let seconds = match seconds.parse::<i64>() {
        Ok(seconds) => seconds,
        Err(_) => {
            let digits: String = seconds.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()?
        }
    };
    let offset = match (split.next(), split.next()) {
        (None, _) => 0,
        (Some(_), Some(_)) => 0,
        (Some(offset), None) => parse_offset(offset).unwrap_or(0),
    };
    Some((seconds, offset))
}

/// `text` without the Unicode white space around it. Bytes that aren't UTF-8 are no white space.
fn trim(text: &[u8]) -> &[u8] {
    let blank = |chunk: Option<Utf8Chunk<'_>>, kept: fn(&str) -> &str| {
        chunk.map_or(0, |chunk| chunk.valid().len() - kept(chunk.valid()).len())
    };
    let text = &text[blank(text.utf8_chunks().next(), str::trim_start)..];
    let last = text
        .utf8_chunks()
        .last()
        .filter(|chunk| chunk.invalid().is_empty());
    &text[..text.len() - blank(last, str::trim_end)]
}

/// Decodes an `author`/`committer` value (`name <email> seconds ±hhmm`).
/// An unparsable time decodes as the epoch in UTC, like jj does. Other bytes after the email than
/// those of times are an error.
fn decode_signature(value: &[u8]) -> Result<pb::Signature, DecodeCommitError> {
    let lossy = || String::from_utf8_lossy(value).into_owned();
    let bad = |reason| DecodeCommitError::MalformedSignature {
        value: lossy(),
        reason,
    };
    let right = value
        .iter()
        .rposition(|&b| b == b'>')
        .ok_or_else(|| bad("closing '>' not found"))?;
    let name_and_email = &value[..right];
    let skip_right = name_and_email
        .iter()
        .rev()
        .take_while(|&&b| b == b'>')
        .count();
    let left = name_and_email
        .iter()
        .position(|&b| b == b'<')
        .ok_or_else(|| bad("opening '<' not found"))?;
    let skip_left = value[left..].iter().take_while(|&&b| b == b'<').count();
    let name = &value[..left];
    let name = name.strip_suffix(b" ").unwrap_or(name);
    let email = value
        .get(left + skip_left..right - skip_right)
        .ok_or_else(|| bad("empty identity"))?;

    let mut rest = &value[right + 1..];
    if rest.first() == Some(&b' ') {
        rest = &rest[1..];
    }
    let time_len = rest
        .iter()
        .position(|&b| !matches!(b, b'+' | b'-' | b'0'..=b'9' | b' ' | b'\t'))
        .unwrap_or(rest.len());
    if time_len < rest.len() {
        return Err(bad("unexpected bytes after the time"));
    }
    // Only ASCII bytes pass the filter above.
    let time = std::str::from_utf8(&rest[..time_len]).unwrap_or_default();
    let (seconds, offset) = parse_time(time).unwrap_or((0, 0));
    let timestamp_millis = seconds
        .checked_mul(1000)
        .ok_or_else(|| DecodeCommitError::TimestampOutOfRange(lossy()))?;

    let text = |bytes: &[u8]| {
        let bytes = trim(bytes);
        if bytes == EMPTY_STRING_PLACEHOLDER {
            String::new()
        } else {
            let mut text = String::from_utf8_lossy(bytes).into_owned();
            text.shrink_to_fit();
            text
        }
    };
    Ok(pb::Signature {
        name: text(name),
        email: text(email),
        timestamp_millis,
        tz_offset_minutes: offset.div_euclid(60),
    })
}

/// Decodes a raw Git commit body into the jj commit model.
///
/// `id` is the commit's object ID (used for the synthetic change ID); it is
/// not verified here. Commits jj could not read (bad `jj:trees` or
/// `jj:conflict-labels` headers, missing or misordered `tree`, `author` and
/// `committer` headers, no empty line after the headers) are rejected, and so are
/// those that name the root commit as a parent, which Git can't read.
pub fn decode_commit(
    id: &[u8],
    payload: &[u8],
    format: &pb::ObjectFormat,
) -> Result<pb::Commit, DecodeCommitError> {
    let id_len = format.object_id_length as usize;
    let change_id_len = format.change_id_length as usize;
    if id.len() != id_len {
        return Err(DecodeCommitError::IdLength {
            len: id.len(),
            expected: id_len,
        });
    }
    if id_len < change_id_len {
        return Err(DecodeCommitError::ChangeIdTooLong {
            change_id_len,
            id_len,
        });
    }
    let (headers, message) = split_commit(payload)?;
    let mut headers = headers.into_iter().peekable();
    let tree_value = expect_header(&mut headers, "tree")?;
    let tree = decode_object_id(&tree_value, id_len).ok_or(DecodeCommitError::MalformedTree)?;
    let mut parents = Vec::new();
    while let Some(header) = headers.next_if(|header| header.name == b"parent") {
        if header.multi_line {
            return Err(DecodeCommitError::MalformedParent);
        }
        parents.push(
            decode_object_id(&header.value, id_len).ok_or(DecodeCommitError::MalformedParent)?,
        );
    }
    if parents.contains(&format.root_commit_id) {
        return Err(DecodeCommitError::RootParent);
    }
    let author = decode_signature(&expect_header(&mut headers, "author")?)?;
    let committer = decode_signature(&expect_header(&mut headers, "committer")?)?;
    let message = message.ok_or(DecodeCommitError::MissingSeparator)?;
    // gitoxide reads an `encoding` here as one line, and nowhere else.
    if headers
        .peek()
        .is_some_and(|header| header.name == b"encoding" && header.multi_line)
    {
        return Err(DecodeCommitError::MalformedEncoding);
    }
    let extra: Vec<Header<'_>> = headers.collect();
    let find = |name: &[u8]| {
        extra
            .iter()
            .find(|header| header.name == name)
            .map(|header| header.value.as_ref())
    };

    if parents.is_empty() {
        parents.push(format.root_commit_id.clone());
    }
    parents.shrink_to_fit();

    let (root_tree, extra_trees) = match find(JJ_TREES_HEADER) {
        None => (vec![tree], Vec::new()),
        Some(value) => {
            let mut terms = value
                .split(|&b| b == b' ')
                .map(|hex| decode_hex(hex).filter(|id| id.len() == id_len))
                .collect::<Option<Vec<_>>>()
                .ok_or(DecodeCommitError::InvalidJjTrees)?;
            // A single term is a resolved tree, which jj writes as a plain `tree` header.
            if terms.len() == 1 || !is_valid_term_count(terms.len()) {
                return Err(DecodeCommitError::JjTreesTermCount(terms.len()));
            }
            terms.shrink_to_fit();
            let extra_trees = if terms.contains(&tree) {
                Vec::new()
            } else {
                vec![tree]
            };
            (terms, extra_trees)
        }
    };

    let conflict_labels = match find(JJ_CONFLICT_LABELS_HEADER) {
        None => Vec::new(),
        Some(value) => {
            let value =
                std::str::from_utf8(value).map_err(|_| DecodeCommitError::ConflictLabelsNotUtf8)?;
            let mut labels: Vec<String> = value.split_terminator('\n').map(str::to_owned).collect();
            labels.shrink_to_fit();
            if !is_valid_term_count(labels.len()) {
                return Err(DecodeCommitError::ConflictLabelsEvenCount(labels.len()));
            }
            let labeled = labels.len() > 1 && labels.iter().any(|label| !label.is_empty());
            if labeled && labels.len() != root_tree.len() {
                return Err(DecodeCommitError::ConflictLabelsMismatch {
                    labels: labels.len(),
                    trees: root_tree.len(),
                });
            }
            labels
        }
    };

    let change_id = find(CHANGE_ID_HEADER)
        .and_then(decode_reverse_hex)
        .filter(|change_id| change_id.len() == change_id_len)
        .unwrap_or_else(|| synthetic_change_id(id, change_id_len));

    let signed = extra
        .iter()
        .any(|header| header.name == b"gpgsig" || header.name == b"gpgsig-sha256");

    let mut description = String::from_utf8_lossy(message).into_owned();
    description.shrink_to_fit();

    Ok(pb::Commit {
        parents,
        root_tree,
        extra_trees,
        conflict_labels,
        change_id: Bytes::from(change_id),
        description,
        author: Some(author),
        committer: Some(committer),
        signed,
    })
}

/// Takes the next header, which must be the single-line header `name`.
fn expect_header<'a>(
    headers: &mut impl Iterator<Item = Header<'a>>,
    name: &'static str,
) -> Result<Cow<'a, [u8]>, DecodeCommitError> {
    match headers.next() {
        Some(header) if header.name == name.as_bytes() && !header.multi_line => Ok(header.value),
        Some(header) => Err(DecodeCommitError::UnexpectedHeader {
            expected: name,
            found: String::from_utf8_lossy(header.name).into_owned(),
        }),
        None => Err(DecodeCommitError::MissingHeader(name)),
    }
}

/// Name of the file jj adds to the synthesized tree of a conflicted commit.
const CONFLICT_README_NAME: &str = "JJ-CONFLICT-README";
/// Content of that file, as written by jj-lib 0.44's `write_tree_conflict`.
const CONFLICT_README: &[u8] = b"This commit was made by jj, https://jj-vcs.dev/.
The commit contains file conflicts, and therefore looks wrong when used with
plain Git or other tools that are unfamiliar with jj.

The .jjconflict-* directories represent the different inputs to the conflict.
For details, see
https://docs.jj-vcs.dev/latest/git-compatibility/#format-mapping-details

If you see this file in your working copy, it probably means that you used a
regular `git` command to check out a conflicted commit. Use `jj abandon` to
recover.
";

/// One tree entry ready to be written.
struct RawEntry<'a> {
    mode: &'static [u8],
    name: Cow<'a, str>,
    id: &'a [u8],
}

impl<'a> RawEntry<'a> {
    fn new(entry: &'a pb::TreeEntry) -> Result<Self, EncodeTreeError> {
        let name = entry.name.as_str();
        if !is_valid_entry_name(name) {
            return Err(EncodeTreeError::InvalidName(name.to_owned()));
        }
        let (mode, id) = match &entry.value {
            Some(Value::File(file)) if file.executable => (MODE_EXECUTABLE, &file.id),
            Some(Value::File(file)) => (MODE_FILE, &file.id),
            Some(Value::SymlinkId(id)) => (MODE_SYMLINK, id),
            Some(Value::TreeId(id)) => (MODE_TREE, id),
            Some(Value::SubmoduleId(id)) => (MODE_SUBMODULE, id),
            None => return Err(EncodeTreeError::MissingValue(name.to_owned())),
        };
        Ok(Self {
            mode,
            name: Cow::Borrowed(name),
            id,
        })
    }

    fn is_tree(&self) -> bool {
        self.mode == MODE_TREE
    }
}

/// Sorts `entries` in Git order and writes them as a tree body.
fn write_tree_entries(mut entries: Vec<RawEntry<'_>>) -> Result<Vec<u8>, EncodeTreeError> {
    let mut names = HashSet::new();
    for entry in &entries {
        if !names.insert(entry.name.as_ref()) {
            return Err(EncodeTreeError::Duplicate(entry.name.clone().into_owned()));
        }
    }
    if let Some(first) = entries.first() {
        let id_len = first.id.len();
        if id_len != 20 && id_len != 32 {
            return Err(EncodeTreeError::UnsupportedIdLength(id_len));
        }
        if let Some(entry) = entries.iter().find(|entry| entry.id.len() != id_len) {
            return Err(EncodeTreeError::MixedIdLengths {
                name: entry.name.clone().into_owned(),
                len: entry.id.len(),
                expected: id_len,
            });
        }
    }
    entries.sort_unstable_by(|a, b| {
        git_name_cmp(
            a.name.as_bytes(),
            a.is_tree(),
            b.name.as_bytes(),
            b.is_tree(),
        )
    });
    let mut out = Vec::new();
    for entry in &entries {
        out.extend_from_slice(entry.mode);
        out.push(b' ');
        out.extend_from_slice(entry.name.as_bytes());
        out.push(0);
        out.extend_from_slice(entry.id);
    }
    Ok(out)
}

/// Encodes a tree body (the bytes Git hashes after `"tree <len>\0"`), as
/// jj's Git backend writes it.
///
/// Entries may be in any order; they are written in Git order. Names that
/// [`decode_tree`] rejects (or that contain NUL), duplicate names, entries
/// without a value and IDs of mixed or unsupported lengths are rejected.
/// Non-executable files are written with mode `100644` and trees with
/// `40000`.
pub fn encode_tree(tree: &pb::Tree) -> Result<Vec<u8>, EncodeTreeError> {
    let entries = tree
        .entries
        .iter()
        .map(RawEntry::new)
        .collect::<Result<Vec<_>, _>>()?;
    write_tree_entries(entries)
}

/// A raw commit body plus objects it references that the caller must store
/// with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedCommit {
    /// The commit body (the bytes Git hashes after `"commit <len>\0"`).
    pub payload: Vec<u8>,
    /// Objects jj-lib's `GitBackend::write_commit` writes along with the
    /// commit, in dependency order (blobs, then trees): for a conflicted
    /// commit the `JJ-CONFLICT-README` blob, then the empty tree if a term of
    /// the root tree is the empty tree, then the synthesized `.jjconflict-*`
    /// tree.
    pub extra_objects: Vec<(ObjectKind, Vec<u8>)>,
}

/// Encodes `commit` as jj-lib 0.44's Git backend writes it unsigned (with the
/// default `git.write-change-id-header = true`).
///
/// Headers, in order: `tree` (the root tree, or for a conflicted commit the
/// synthesized `.jjconflict-*` tree), `parent` (none when the only parent is
/// the format's root commit), `author`, `committer`, `jj:conflict-labels`
/// (when there is more than one label), `jj:trees` (when conflicted) and
/// `change-id` (reverse hex). The description follows verbatim. Timestamps
/// are written in whole seconds (`timestamp_millis.div_euclid(1000)`), and
/// an empty name or email as `JJ_EMPTY_STRING`.
///
/// jj builds the synthesized tree of a conflicted commit from the conflict's
/// terms (`.jjconflict-base-N` for the removed terms, `.jjconflict-side-N`
/// for the added ones), a `JJ-CONFLICT-README` blob, and every entry of the
/// first term's tree except `.jjconflict*` and `JJ-CONFLICT-README` entries.
/// `first_tree` must therefore be the decoded tree of `commit.root_tree[0]`
/// (an empty tree when that term is the empty tree) when the commit is
/// conflicted; it is ignored otherwise. Its entries are re-encoded like
/// [`encode_tree`] does, so a first tree with non-canonical modes (`100664`,
/// `040000`) yields a different synthesized tree than jj's raw copy.
///
/// [`decode_commit`] of the payload returns `commit` with `extra_trees` set
/// to the synthesized tree and `signed` false. Commits jj refuses to write
/// (no parents, the root commit next to other parents, labels containing a
/// newline) and commits it cannot represent (an even number of root trees,
/// labels not matching the trees, IDs of the wrong length, names or emails
/// containing `<`, `>` or a newline, time zone offsets of 100 hours or more)
/// are rejected.
pub fn encode_commit(
    commit: &pb::Commit,
    format: &pb::ObjectFormat,
    first_tree: Option<&pb::Tree>,
) -> Result<EncodedCommit, EncodeCommitError> {
    let id_len = format.object_id_length as usize;
    let check_id = |what, id: &[u8]| {
        if id.len() == id_len {
            Ok(())
        } else {
            Err(EncodeCommitError::IdLength {
                what,
                len: id.len(),
                expected: id_len,
            })
        }
    };
    let terms = &commit.root_tree;
    if !is_valid_term_count(terms.len()) {
        return Err(EncodeCommitError::RootTreeTermCount(terms.len()));
    }
    for term in terms {
        check_id("root tree", term)?;
    }

    let mut extra_objects = Vec::new();
    let (tree_id, conflict_tree) = if let [tree] = terms.as_slice() {
        (tree.clone(), None)
    } else {
        let first_tree = first_tree.ok_or(EncodeCommitError::MissingFirstTree)?;
        let readme_id = object_id(ObjectKind::File, CONFLICT_README, id_len)?;
        let term_entry = |side: &str, i: usize, id| RawEntry {
            mode: MODE_TREE,
            name: Cow::Owned(format!(".jjconflict-{side}-{i}")),
            id,
        };
        let bases = terms
            .iter()
            .skip(1)
            .step_by(2)
            .enumerate()
            .map(|(i, id)| term_entry("base", i, id));
        let sides = terms
            .iter()
            .step_by(2)
            .enumerate()
            .map(|(i, id)| term_entry("side", i, id));
        let mut entries: Vec<RawEntry<'_>> = bases.chain(sides).collect();
        entries.push(RawEntry {
            mode: MODE_FILE,
            name: Cow::Borrowed(CONFLICT_README_NAME),
            id: &readme_id,
        });
        for entry in &first_tree.entries {
            if !entry.name.starts_with(".jjconflict") && entry.name != CONFLICT_README_NAME {
                entries.push(RawEntry::new(entry)?);
            }
        }
        let payload = write_tree_entries(entries)?;
        extra_objects.push((ObjectKind::File, CONFLICT_README.to_vec()));
        (
            Bytes::from(object_id(ObjectKind::Tree, &payload, id_len)?),
            Some(payload),
        )
    };
    if terms.contains(&format.empty_tree_id) {
        extra_objects.push((ObjectKind::Tree, Vec::new()));
    }
    if let Some(payload) = conflict_tree {
        extra_objects.push((ObjectKind::Tree, payload));
    }

    if commit.parents.is_empty() {
        return Err(EncodeCommitError::NoParents);
    }
    let mut parents = Vec::new();
    for parent in &commit.parents {
        if *parent == format.root_commit_id {
            if commit.parents.len() > 1 {
                return Err(EncodeCommitError::RootParentOfMerge);
            }
        } else {
            check_id("parent", parent)?;
            parents.push(parent);
        }
    }

    let labels = &commit.conflict_labels;
    if labels.len() > 1 {
        if labels.len() != terms.len() {
            return Err(EncodeCommitError::ConflictLabelsMismatch {
                labels: labels.len(),
                trees: terms.len(),
            });
        }
        if labels.iter().any(|label| label.contains('\n')) {
            return Err(EncodeCommitError::NewlineInConflictLabel);
        }
    }

    let mut out = Vec::new();
    write_header(&mut out, b"tree", hex::encode(&tree_id).as_bytes());
    for parent in parents {
        write_header(&mut out, b"parent", hex::encode(parent).as_bytes());
    }
    write_signature(&mut out, "author", commit.author.as_ref())?;
    write_signature(&mut out, "committer", commit.committer.as_ref())?;
    if labels.len() > 1 {
        let mut value = labels.join("\n");
        value.push('\n');
        write_header(&mut out, JJ_CONFLICT_LABELS_HEADER, value.as_bytes());
    }
    if terms.len() > 1 {
        let value = terms.iter().map(hex::encode).collect::<Vec<_>>().join(" ");
        write_header(&mut out, JJ_TREES_HEADER, value.as_bytes());
    }
    write_header(
        &mut out,
        CHANGE_ID_HEADER,
        encode_reverse_hex(&commit.change_id).as_bytes(),
    );
    out.push(b'\n');
    out.extend_from_slice(commit.description.as_bytes());
    Ok(EncodedCommit {
        payload: out,
        extra_objects,
    })
}

/// Writes a header the way gitoxide does: continuation lines start with a
/// space, and a newline ends the header unless the value ends with one.
fn write_header(out: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    out.extend_from_slice(name);
    out.push(b' ');
    for (i, line) in value.split_inclusive(|&b| b == b'\n').enumerate() {
        if i > 0 {
            out.push(b' ');
        }
        out.extend_from_slice(line);
    }
    if !value.ends_with(b"\n") {
        out.push(b'\n');
    }
}

/// Writes an `author`/`committer` header like jj's `signature_to_git` and
/// gitoxide's signature writer.
fn write_signature(
    out: &mut Vec<u8>,
    name: &'static str,
    signature: Option<&pb::Signature>,
) -> Result<(), EncodeCommitError> {
    let signature = signature.ok_or(EncodeCommitError::MissingSignature(name))?;
    fn token<'a>(what: &'static str, value: &'a str) -> Result<&'a [u8], EncodeCommitError> {
        if value.contains(['<', '>', '\n']) {
            Err(EncodeCommitError::InvalidIdentity {
                what,
                value: value.to_owned(),
            })
        } else if value.is_empty() {
            Ok(EMPTY_STRING_PLACEHOLDER)
        } else {
            Ok(value.as_bytes())
        }
    }
    let seconds = signature.timestamp_millis.div_euclid(1000);
    let offset = signature
        .tz_offset_minutes
        .checked_mul(60)
        .ok_or(EncodeCommitError::TzOffsetOutOfRange(name))?;
    let offset_abs = offset.unsigned_abs();
    let hours = offset_abs / 3600;
    let minutes = (offset_abs - hours * 3600) / 60;
    if hours > 99 {
        return Err(EncodeCommitError::TzOffsetOutOfRange(name));
    }
    let sign = if offset < 0 { '-' } else { '+' };
    out.extend_from_slice(name.as_bytes());
    out.push(b' ');
    out.extend_from_slice(token(name, &signature.name)?);
    out.extend_from_slice(b" <");
    out.extend_from_slice(token(name, &signature.email)?);
    out.extend_from_slice(format!("> {seconds} {sign}{hours:02}{minutes:02}\n").as_bytes());
    Ok(())
}

/// Encodes bytes as jj's "reverse hex" (digits `z` to `k` for 0 to 15).
pub fn encode_reverse_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"zyxwvutsrqponmlk";
    bytes
        .iter()
        .flat_map(|b| [DIGITS[usize::from(b >> 4)], DIGITS[usize::from(b & 15)]])
        .map(char::from)
        .collect()
}

/// The signature of a raw commit as jj-lib's Git backend reports it in
/// `backend::SecureSig`: `Some((data, sig))` where `data` is the commit
/// without its first `gpgsig` header and `sig` that header's value (with the
/// continuation lines' leading spaces removed and their newlines kept).
///
/// Like jj (through gitoxide's `CommitRefIter::signature`), only a `gpgsig`
/// header counts: a commit signed only with `gpgsig-sha256` yields `None`,
/// even though [`decode_commit`] reports it as signed.
pub fn commit_signature(payload: &[u8]) -> Result<Option<(Vec<u8>, Vec<u8>)>, DecodeCommitError> {
    let (headers, _) = split_commit(payload)?;
    let Some(header) = headers.iter().find(|header| header.name == b"gpgsig") else {
        return Ok(None);
    };
    let mut data = payload[..header.range.start].to_vec();
    data.extend_from_slice(&payload[header.range.end..]);
    Ok(Some((data, header.value.to_vec())))
}

/// The unsigned raw commit `payload` with the armored signature `sig` in a `gpgsig` header after
/// its other headers, where Git and jj put it. [`commit_signature`] of the result gives
/// `payload` back.
pub fn add_commit_signature(payload: &[u8], sig: &str) -> Result<Vec<u8>, DecodeCommitError> {
    let (headers, _) = split_commit(payload)?;
    let end = headers.last().map_or(0, |header| header.range.end);
    let header = format!("gpgsig {}\n", sig.trim_end().replace('\n', "\n "));
    let mut signed = Vec::with_capacity(payload.len() + header.len());
    signed.extend_from_slice(&payload[..end]);
    signed.extend_from_slice(header.as_bytes());
    signed.extend_from_slice(&payload[end..]);
    Ok(signed)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // Fixtures are raw object bodies written by `git` and `jj` 0.44 and
    // dumped with `git cat-file`; their file names are listed with their
    // Git object IDs below.
    const TREE_MODES: &[u8] = include_bytes!("../testdata/git/tree-modes");
    const TREE_CONFLICT: &[u8] = include_bytes!("../testdata/git/tree-conflict");
    const COMMIT_ROOT: &[u8] = include_bytes!("../testdata/git/commit-root");
    const COMMIT_CHILD: &[u8] = include_bytes!("../testdata/git/commit-child");
    const COMMIT_SIGNED: &[u8] = include_bytes!("../testdata/git/commit-signed");
    const COMMIT_CONFLICT: &[u8] = include_bytes!("../testdata/git/commit-conflict");
    const COMMIT_EMPTY_IDENTITY: &[u8] = include_bytes!("../testdata/git/commit-empty-identity");

    fn id(hex: &str) -> Bytes {
        Bytes::from(hex::decode(hex).unwrap())
    }

    pub(crate) fn format() -> pb::ObjectFormat {
        pb::ObjectFormat {
            name: FORMAT_NAME.into(),
            object_id_length: 20,
            change_id_length: 16,
            root_commit_id: Bytes::from(vec![0; 20]),
            root_change_id: Bytes::from(vec![0; 16]),
            empty_tree_id: id("4b825dc642cb6eb9a060e54bf8d69288fbee4904"),
        }
    }

    fn decode(payload: &[u8], hex: &str) -> pb::Commit {
        let commit_id = object_id(ObjectKind::Commit, payload, 20).unwrap();
        assert_eq!(hex::encode(&commit_id), hex);
        decode_commit(&commit_id, payload, &format()).unwrap()
    }

    #[test]
    fn object_ids() {
        let blob = object_id(ObjectKind::File, b"hello\n", 20).unwrap();
        assert_eq!(
            hex::encode(blob),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
        let symlink = object_id(ObjectKind::Symlink, b"a.b", 20).unwrap();
        assert_eq!(
            hex::encode(symlink),
            "f6f28df96c2b40c951164286e08be7c38ec74851"
        );
        let empty = object_id(ObjectKind::Tree, b"", 20).unwrap();
        assert_eq!(
            hex::encode(empty),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        );
        let tree = object_id(ObjectKind::Tree, TREE_MODES, 20).unwrap();
        assert_eq!(
            hex::encode(tree),
            "ade4496f7829947054a03060127e2eeb3e4286a4"
        );
        assert!(object_id(ObjectKind::File, b"", 32).is_err());
    }

    #[test]
    fn tree_with_every_mode_in_git_order() {
        let tree = decode_tree(TREE_MODES, 20).unwrap();
        let hello = id("ce013625030ba8dba906f756967f9e9ca394464a");
        let file = |id: &Bytes, executable| {
            Value::File(pb::File {
                id: id.clone(),
                executable,
            })
        };
        let entries: Vec<(&str, Value)> = tree
            .entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.value.clone().unwrap()))
            .collect();
        assert_eq!(
            entries,
            vec![
                ("a-b", file(&hello, false)),
                ("a.b", file(&hello, false)),
                (
                    "a",
                    Value::TreeId(id("66c31ab1b81cb3c5a77682b67611d2d6984ba73d"))
                ),
                ("a0", file(&hello, false)),
                (
                    "link",
                    Value::SymlinkId(id("f6f28df96c2b40c951164286e08be7c38ec74851"))
                ),
                (
                    "run.sh",
                    file(&id("4163036efa65bd4a469e752267498f01ea36a55c"), true)
                ),
                (
                    "sub",
                    Value::SubmoduleId(id("0123456789abcdef0123456789abcdef01234567"))
                ),
            ]
        );
        assert!(decode_tree(b"", 20).unwrap().entries.is_empty());
    }

    fn raw_tree(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (mode, name) in entries {
            out.extend_from_slice(format!("{mode} {name}\0").as_bytes());
            out.extend_from_slice(&[7; 20]);
        }
        out
    }

    #[test]
    fn tree_validation() {
        // "a/" sorts after "a.b" and before "a0".
        assert!(decode_tree(&raw_tree(&[("40000", "a"), ("100644", "a.b")]), 20).is_err());
        assert!(decode_tree(&raw_tree(&[("100644", "a0"), ("40000", "a")]), 20).is_err());
        // A file "a" sorts before "a.b"; a tree "a" after it.
        assert!(decode_tree(&raw_tree(&[("100644", "a"), ("100644", "a.b")]), 20).is_ok());
        assert!(decode_tree(&raw_tree(&[("100644", "a"), ("40000", "a")]), 20).is_err());
        assert!(
            decode_tree(
                &raw_tree(&[("100644", "a"), ("100644", "a.b"), ("040000", "a")]),
                20
            )
            .is_err()
        );
        assert!(decode_tree(&raw_tree(&[("100644", "b"), ("100644", "b")]), 20).is_err());
        assert!(decode_tree(&raw_tree(&[("100664", "x")]), 20).is_ok());
        assert!(decode_tree(&raw_tree(&[("040000", "x")]), 20).is_ok());
        assert!(decode_tree(&raw_tree(&[("100600", "x")]), 20).is_err());
        assert!(decode_tree(&raw_tree(&[("644", "x")]), 20).is_err());
        for name in ["", ".", "..", "a/b"] {
            assert!(decode_tree(&raw_tree(&[("100644", name)]), 20).is_err());
        }
        let mut non_utf8 = b"100644 \xff\0".to_vec();
        non_utf8.extend_from_slice(&[7; 20]);
        assert!(decode_tree(&non_utf8, 20).is_err());
        let full = raw_tree(&[("100644", "x")]);
        for len in 1..full.len() {
            assert!(decode_tree(&full[..len], 20).is_err(), "{len}");
        }
    }

    #[test]
    fn git_order() {
        let cmp = |a: &str, at, b: &str, bt| git_name_cmp(a.as_bytes(), at, b.as_bytes(), bt);
        assert_eq!(cmp("a", false, "a.b", false), Ordering::Less);
        assert_eq!(cmp("a.b", false, "a", true), Ordering::Less);
        assert_eq!(cmp("a", true, "a0", false), Ordering::Less);
        assert_eq!(cmp("a", false, "a", true), Ordering::Less);
        assert_eq!(cmp("a", true, "a", true), Ordering::Equal);
        assert_eq!(cmp("ab", false, "a", true), Ordering::Greater);
    }

    #[test]
    fn plain_git_root_commit() {
        let commit = decode(COMMIT_ROOT, "d7e5a327fb4cb5bbd1734da944ba7666d24c069f");
        assert_eq!(commit.parents, vec![format().root_commit_id]);
        assert_eq!(
            commit.root_tree,
            vec![id("ade4496f7829947054a03060127e2eeb3e4286a4")]
        );
        assert!(commit.extra_trees.is_empty());
        assert!(commit.conflict_labels.is_empty());
        // `jj log -T change_id` on the imported commit.
        assert_eq!(
            encode_reverse_hex(&commit.change_id),
            "kqtzwxvotttlumxxquoxnlrommpmwxmk"
        );
        assert_eq!(commit.description, "first line\n\nbody with ünïcode\n");
        assert_eq!(
            commit.author,
            Some(pb::Signature {
                name: "Alice Example".into(),
                email: "alice@example.com".into(),
                timestamp_millis: 1_700_000_000_000,
                tz_offset_minutes: 90,
            })
        );
        assert_eq!(
            commit.committer,
            Some(pb::Signature {
                name: "Bob Example".into(),
                email: "bob@example.com".into(),
                timestamp_millis: 1_700_000_100_000,
                tz_offset_minutes: -420,
            })
        );
        assert!(!commit.signed);
    }

    #[test]
    fn plain_git_child_commit() {
        let commit = decode(COMMIT_CHILD, "d6052a112354a3ba91aa30c63c2a75bd4764f778");
        assert_eq!(
            commit.parents,
            vec![id("d7e5a327fb4cb5bbd1734da944ba7666d24c069f")]
        );
        assert_eq!(
            encode_reverse_hex(&commit.change_id),
            "yllkxtlxompluvwntwznuurqumnuxpnv"
        );
        assert_eq!(commit.description, "second\n");
    }

    #[test]
    fn signed_commit() {
        let commit = decode(COMMIT_SIGNED, "cadbbfe6a970a5626bb8597021e81e43c5d486ff");
        assert!(commit.signed);
        assert_eq!(
            commit.parents,
            vec![id("d6052a112354a3ba91aa30c63c2a75bd4764f778")]
        );
        assert_eq!(
            encode_reverse_hex(&commit.change_id),
            "kktyxopwnxsrysrvzlqpymmtvtpuzlqu"
        );
        assert_eq!(commit.description, "signed\n");
    }

    #[test]
    fn conflicted_jj_commit() {
        let commit = decode(COMMIT_CONFLICT, "e19cc81f90caf568e9844f59d6e753fda11954e1");
        assert_eq!(
            commit.parents,
            vec![id("81bb3e6d835865a6e8117971a6e7696a7e27c431")]
        );
        assert_eq!(
            commit.root_tree,
            vec![
                id("b8c58af0e4c91c626b937e1d68ae37a3d45b9ae2"),
                id("c8aeb034b6b1d3f1d84cc0545c83f3a1b0ea9115"),
                id("71c6e0f54cf4dbcf53ab0df7f12707438af1f449"),
            ]
        );
        assert_eq!(
            commit.extra_trees,
            vec![id("fee9c767725a94ab80bcd09d0faa613622b96e88")]
        );
        assert_eq!(
            commit.conflict_labels,
            vec![
                "mqvxnnqy 81bb3e6d \"side1\" (rebase destination)",
                "lvltxkok d788553c \"base\" (parents of rebased revision)",
                "xyqvuroo 21438eff \"side2\" (rebased revision)",
            ]
        );
        assert_eq!(
            encode_reverse_hex(&commit.change_id),
            "xyqvuroowqqmvzvspnvwptsvktxlxrxt"
        );
        assert_eq!(commit.description, "side2\n");
        assert_eq!(
            commit
                .author
                .as_ref()
                .map(|a| (a.timestamp_millis, a.tz_offset_minutes)),
            Some((1_767_315_845_000, 120))
        );
        assert!(!commit.signed);

        // The synthesized tree holds the terms as `.jjconflict-*` subtrees.
        let tree = decode_tree(TREE_CONFLICT, 20).unwrap();
        let names: Vec<&str> = tree.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [
                ".jjconflict-base-0",
                ".jjconflict-side-0",
                ".jjconflict-side-1",
                "JJ-CONFLICT-README",
                "f"
            ]
        );
    }

    #[test]
    fn empty_identity_and_negative_offset() {
        let commit = decode(
            COMMIT_EMPTY_IDENTITY,
            "4bde35e75cdb4e4d052b87210978d4748ba9f7f9",
        );
        let author = commit.author.unwrap();
        assert_eq!(author.name, "");
        assert_eq!(author.email, "");
        assert_eq!(author.tz_offset_minutes, -330);
        assert_eq!(
            encode_reverse_hex(&commit.change_id),
            "ounutklxrvpvvlskxrynuuvyzlqlzzrv"
        );
    }

    #[test]
    fn synthetic_change_id_vector() {
        // jj-lib: last 16 bytes of the commit id, reversed, bits reversed.
        let commit_id = id("d7e5a327fb4cb5bbd1734da944ba7666d24c069f");
        let change_id = synthetic_change_id(&commit_id, 16);
        assert_eq!(hex::encode(&change_id), "f960324b666e5d2295b2ce8bddad32df");
        assert_eq!(
            encode_reverse_hex(&change_id),
            "kqtzwxvotttlumxxquoxnlrommpmwxmk"
        );
    }

    #[test]
    fn reverse_hex() {
        assert_eq!(decode_reverse_hex(b"zzky"), Some(vec![0x00, 0xf1]));
        assert_eq!(decode_reverse_hex(b"ZZKY"), Some(vec![0x00, 0xf1]));
        assert_eq!(decode_reverse_hex(b""), Some(vec![]));
        assert_eq!(decode_reverse_hex(b"zzk"), None);
        assert_eq!(decode_reverse_hex(b"zzja"), None);
    }

    fn commit_with(headers: &str) -> Vec<u8> {
        format!(
            "tree ade4496f7829947054a03060127e2eeb3e4286a4\n\
             author A <a@b> 1 +0000\n\
             committer A <a@b> 1 +0000\n\
             {headers}\n\
             message\n"
        )
        .into_bytes()
    }

    #[test]
    fn header_derivation_rules() {
        let commit_id = [0x5a; 20];
        let decode = |payload: &[u8]| decode_commit(&commit_id, payload, &format());

        // A change-id of the wrong length falls back to the synthetic id.
        let commit = decode(&commit_with("change-id zzzz\n")).unwrap();
        assert_eq!(commit.change_id, synthetic_change_id(&commit_id, 16));
        let commit = decode(&commit_with("change-id zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzy\n")).unwrap();
        assert_eq!(
            commit.change_id.as_ref(),
            &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]
        );

        // jj:trees containing the `tree` header: no extra tree.
        let trees = "ade4496f7829947054a03060127e2eeb3e4286a4 \
                     4b825dc642cb6eb9a060e54bf8d69288fbee4904 \
                     66c31ab1b81cb3c5a77682b67611d2d6984ba73d";
        let commit = decode(&commit_with(&format!("jj:trees {trees}\n"))).unwrap();
        assert_eq!(commit.root_tree.len(), 3);
        assert!(commit.extra_trees.is_empty());
        // Single or even term counts and bad ids are rejected.
        assert!(
            decode(&commit_with(
                "jj:trees ade4496f7829947054a03060127e2eeb3e4286a4\n"
            ))
            .is_err()
        );
        assert!(
            decode(&commit_with(
                "jj:trees ade4496f7829947054a03060127e2eeb3e4286a4 ade4496f7829947054a03060127e2eeb3e4286a4\n"
            ))
            .is_err()
        );
        assert!(decode(&commit_with("jj:trees a b c\n")).is_err());

        // Conflict labels must be an odd number matching the trees.
        assert!(decode(&commit_with("jj:conflict-labels a\n b\n")).is_err());
        assert!(
            decode(&commit_with(&format!(
                "jj:trees {trees}\njj:conflict-labels a\n b\n c\n d\n e\n"
            )))
            .is_err()
        );
        let commit = decode(&commit_with("jj:conflict-labels only\n")).unwrap();
        assert_eq!(commit.conflict_labels, ["only"]);

        // Unknown multi-line headers (e.g. mergetag) are skipped; gpgsig-sha256
        // marks the commit as signed.
        let commit = decode(&commit_with(
            "mergetag object 1\n type commit\n \n -----END-----\ngpgsig-sha256 x\n y\n",
        ))
        .unwrap();
        assert!(commit.signed);
        assert_eq!(commit.description, "message\n");

        // No message.
        let commit = decode(
            b"tree ade4496f7829947054a03060127e2eeb3e4286a4\n\
              author A <a@b> 1 +0000\n\
              committer A <a@b> 1 +0000\n\n",
        )
        .unwrap();
        assert_eq!(commit.description, "");

        // Unparsable times decode as the epoch, like jj.
        let commit = decode(
            "tree ade4496f7829947054a03060127e2eeb3e4286a4\n\
              author  \u{a0}A  < a@b\t> + -\n\
              committer A <a@b> 12 +-100\n\n"
                .as_bytes(),
        )
        .unwrap();
        let author = commit.author.unwrap();
        assert_eq!((author.timestamp_millis, author.tz_offset_minutes), (0, 0));
        assert_eq!((&*author.name, &*author.email), ("A", "a@b"));
        let committer = commit.committer.unwrap();
        assert_eq!(
            (committer.timestamp_millis, committer.tz_offset_minutes),
            (12_000, 0)
        );
    }

    #[test]
    fn malformed_commits() {
        let commit_id = [1; 20];
        let decode = |payload: &[u8]| decode_commit(&commit_id, payload, &format());
        let tree = "tree ade4496f7829947054a03060127e2eeb3e4286a4\n";
        let sig = "author A <a@b> 1 +0000\ncommitter A <a@b> 1 +0000\n\n";
        // Missing or misordered headers.
        assert!(decode(sig.as_bytes()).is_err());
        assert!(decode(tree.as_bytes()).is_err());
        assert!(decode(format!("{sig}{tree}").as_bytes()).is_err());
        assert!(
            decode(
                format!(
                    "{tree}author A <a@b> 1 +0000\nparent {}\ncommitter A <a@b> 1 +0000\n",
                    "0".repeat(40)
                )
                .as_bytes()
            )
            .is_err()
        );
        assert!(decode(format!("tree {}\n{sig}", "A".repeat(40)).as_bytes()).is_err());
        assert!(decode(format!("tree abc\n{sig}").as_bytes()).is_err());
        assert!(decode(format!("{tree}parent xyz\n{sig}").as_bytes()).is_err());
        assert!(
            decode(format!("{tree}author A a@b 1 +0000\ncommitter A <a@b> 1 +0000\n").as_bytes())
                .is_err()
        );
        // Truncated header line and header without a value separator.
        let headers = sig.trim_end();
        assert!(decode(format!("{tree}{headers}\nfoo bar").as_bytes()).is_err());
        assert!(decode(format!("{tree}{headers}\nfoo\n\nmsg").as_bytes()).is_err());
        // jj reads neither headers without an end nor bytes after a time, and Git no parent zero.
        assert!(decode(format!("{tree}{sig}").as_bytes()).is_ok());
        assert_eq!(
            decode(format!("{tree}{headers}\n").as_bytes()),
            Err(DecodeCommitError::MissingSeparator)
        );
        let late = sig.replacen("+0000", "+0000 soon", 1);
        assert!(matches!(
            decode(format!("{tree}{late}").as_bytes()),
            Err(DecodeCommitError::MalformedSignature { .. })
        ));
        let zero = "0".repeat(40);
        assert_eq!(
            decode(format!("{tree}parent {zero}\n{sig}").as_bytes()),
            Err(DecodeCommitError::RootParent)
        );
        // Wrong commit id length.
        assert!(decode_commit(&[1; 19], COMMIT_ROOT, &format()).is_err());
        // Truncated real commits never panic.
        for len in 0..COMMIT_CONFLICT.len() {
            let _ = decode(&COMMIT_CONFLICT[..len]);
        }
    }

    fn sig(name: &str, email: &str, timestamp_millis: i64, tz: i32) -> Option<pb::Signature> {
        Some(pb::Signature {
            name: name.into(),
            email: email.into(),
            timestamp_millis,
            tz_offset_minutes: tz,
        })
    }

    fn base_commit() -> pb::Commit {
        pb::Commit {
            parents: vec![id("d6052a112354a3ba91aa30c63c2a75bd4764f778")],
            root_tree: vec![id("ade4496f7829947054a03060127e2eeb3e4286a4")],
            extra_trees: Vec::new(),
            conflict_labels: Vec::new(),
            change_id: Bytes::from(vec![0x0f; 16]),
            description: "message\n".into(),
            author: sig("Alice", "alice@example.com", 1_700_000_000_000, 90),
            committer: sig("Bob", "bob@example.com", 1_700_000_100_000, -420),
            signed: false,
        }
    }

    /// Encodes `commit` and checks that decoding returns it, with the
    /// synthesized tree (the last extra object) as its extra tree.
    fn round_trip(commit: &pb::Commit, first_tree: Option<&pb::Tree>) -> EncodedCommit {
        let encoded = encode_commit(commit, &format(), first_tree).unwrap();
        let commit_id = object_id(ObjectKind::Commit, &encoded.payload, 20).unwrap();
        let decoded = decode_commit(&commit_id, &encoded.payload, &format()).unwrap();
        let mut expected = commit.clone();
        if commit.root_tree.len() > 1 {
            let (kind, tree) = encoded.extra_objects.last().unwrap();
            assert_eq!(*kind, ObjectKind::Tree);
            expected.extra_trees =
                vec![Bytes::from(object_id(ObjectKind::Tree, tree, 20).unwrap())];
        }
        assert_eq!(decoded, expected);
        encoded
    }

    fn file_entry(name: &str, id: Bytes) -> pb::TreeEntry {
        pb::TreeEntry {
            name: name.into(),
            value: Some(Value::File(pb::File {
                id,
                executable: false,
            })),
        }
    }

    fn tree_entry(name: &str, id: Bytes) -> pb::TreeEntry {
        pb::TreeEntry {
            name: name.into(),
            value: Some(Value::TreeId(id)),
        }
    }

    #[test]
    fn encode_resolved_commits() {
        let commit = base_commit();
        let encoded = round_trip(&commit, None);
        assert_eq!(
            String::from_utf8(encoded.payload).unwrap(),
            "tree ade4496f7829947054a03060127e2eeb3e4286a4\n\
             parent d6052a112354a3ba91aa30c63c2a75bd4764f778\n\
             author Alice <alice@example.com> 1700000000 +0130\n\
             committer Bob <bob@example.com> 1700000100 -0700\n\
             change-id zkzkzkzkzkzkzkzkzkzkzkzkzkzkzkzk\n\
             \n\
             message\n"
        );
        assert!(encoded.extra_objects.is_empty());
        // The first tree is ignored for resolved commits.
        let tree = pb::Tree {
            entries: vec![file_entry(
                "x",
                id("ce013625030ba8dba906f756967f9e9ca394464a"),
            )],
        };
        assert_eq!(
            encode_commit(&commit, &format(), Some(&tree)).unwrap(),
            encode_commit(&commit, &format(), None).unwrap()
        );

        // A root parent is not written.
        let root_child = pb::Commit {
            parents: vec![format().root_commit_id],
            ..base_commit()
        };
        let encoded = round_trip(&root_child, None);
        assert!(!encoded.payload.windows(7).any(|w| w == b"parent "));

        // Merge parents keep their order.
        let merge = pb::Commit {
            parents: vec![
                id("d6052a112354a3ba91aa30c63c2a75bd4764f778"),
                id("d7e5a327fb4cb5bbd1734da944ba7666d24c069f"),
                id("81bb3e6d835865a6e8117971a6e7696a7e27c431"),
            ],
            ..base_commit()
        };
        round_trip(&merge, None);

        // Empty description: the payload ends with the blank line.
        let empty = pb::Commit {
            description: String::new(),
            ..base_commit()
        };
        let encoded = round_trip(&empty, None);
        assert!(encoded.payload.ends_with(b"zk\n\n"));

        // Descriptions are written verbatim.
        for description in ["no newline", "\n\nleading\n\n\n", "ünïcödé 🦀\r\n"] {
            round_trip(
                &pb::Commit {
                    description: description.into(),
                    ..base_commit()
                },
                None,
            );
        }

        // Unicode identities, negative offsets and timestamps, empty identities.
        let encoded = round_trip(
            &pb::Commit {
                author: sig("Zoë Ünïcode", "zoë@exämple.org", -5_000, -330),
                committer: sig("", "", 0, -1),
                ..base_commit()
            },
            None,
        );
        let text = String::from_utf8(encoded.payload).unwrap();
        assert!(text.contains("\nauthor Zoë Ünïcode <zoë@exämple.org> -5 -0530\n"));
        assert!(text.contains("\ncommitter JJ_EMPTY_STRING <JJ_EMPTY_STRING> 0 -0001\n"));
        round_trip(
            &pb::Commit {
                author: sig("A", "a@b", 1_000, 5999),
                committer: sig("A", "a@b", 1_000, -5999),
                ..base_commit()
            },
            None,
        );

        // Sub-second timestamps are truncated toward negative infinity, like jj.
        let encoded = encode_commit(
            &pb::Commit {
                author: sig("A", "a@b", -1, 0),
                committer: sig("A", "a@b", 1_999, 0),
                ..base_commit()
            },
            &format(),
            None,
        )
        .unwrap();
        let text = String::from_utf8(encoded.payload).unwrap();
        assert!(text.contains("\nauthor A <a@b> -1 +0000\n"));
        assert!(text.contains("\ncommitter A <a@b> 1 +0000\n"));
    }

    #[test]
    fn encode_jj_fixtures() {
        let commit = decode(
            COMMIT_EMPTY_IDENTITY,
            "4bde35e75cdb4e4d052b87210978d4748ba9f7f9",
        );
        let encoded = encode_commit(&commit, &format(), None).unwrap();
        assert_eq!(encoded.payload, COMMIT_EMPTY_IDENTITY);
        assert!(encoded.extra_objects.is_empty());

        // The synthesized tree copies the first tree's entries except
        // `.jjconflict*` and the README, so the synthesized tree itself can
        // stand in for the first tree.
        let commit = decode(COMMIT_CONFLICT, "e19cc81f90caf568e9844f59d6e753fda11954e1");
        let first_tree = decode_tree(TREE_CONFLICT, 20).unwrap();
        let encoded = encode_commit(&commit, &format(), Some(&first_tree)).unwrap();
        assert_eq!(encoded.payload, COMMIT_CONFLICT);
        assert_eq!(
            encoded.extra_objects,
            vec![
                (ObjectKind::File, CONFLICT_README.to_vec()),
                (ObjectKind::Tree, TREE_CONFLICT.to_vec()),
            ]
        );
        let only_f = pb::Tree {
            entries: vec![
                first_tree
                    .entries
                    .iter()
                    .find(|entry| entry.name == "f")
                    .unwrap()
                    .clone(),
            ],
        };
        assert_eq!(
            encode_commit(&commit, &format(), Some(&only_f)).unwrap(),
            encoded
        );
    }

    #[test]
    fn encode_conflicted_commits() {
        let t = |n: u8| Bytes::from(vec![n; 20]);
        let first_tree = pb::Tree {
            entries: vec![
                file_entry("f", id("ce013625030ba8dba906f756967f9e9ca394464a")),
                tree_entry("dir", t(9)),
                tree_entry(".jjconflict-side-7", t(8)),
                file_entry(".jjconflict", t(8)),
                file_entry(CONFLICT_README_NAME, t(8)),
            ],
        };
        let three = pb::Commit {
            root_tree: vec![t(1), t(2), t(3)],
            ..base_commit()
        };
        let encoded = round_trip(&three, Some(&first_tree));
        let text = String::from_utf8_lossy(&encoded.payload).into_owned();
        assert!(text.contains(&format!(
            "\njj:trees {} {} {}\nchange-id ",
            "01".repeat(20),
            "02".repeat(20),
            "03".repeat(20)
        )));
        assert!(!text.contains("jj:conflict-labels"));
        let (_, tree) = encoded.extra_objects.last().unwrap();
        let names: Vec<(String, Value)> = decode_tree(tree, 20)
            .unwrap()
            .entries
            .into_iter()
            .map(|entry| (entry.name, entry.value.unwrap()))
            .collect();
        let readme_id = Bytes::from(object_id(ObjectKind::File, CONFLICT_README, 20).unwrap());
        assert_eq!(
            names,
            vec![
                (".jjconflict-base-0".into(), Value::TreeId(t(2))),
                (".jjconflict-side-0".into(), Value::TreeId(t(1))),
                (".jjconflict-side-1".into(), Value::TreeId(t(3))),
                (
                    CONFLICT_README_NAME.into(),
                    Value::File(pb::File {
                        id: readme_id,
                        executable: false
                    })
                ),
                ("dir".into(), Value::TreeId(t(9))),
                (
                    "f".into(),
                    Value::File(pb::File {
                        id: id("ce013625030ba8dba906f756967f9e9ca394464a"),
                        executable: false
                    })
                ),
            ]
        );
        assert_eq!(encoded.extra_objects.len(), 2);
        assert_eq!(
            encoded.extra_objects[0],
            (ObjectKind::File, CONFLICT_README.to_vec())
        );

        // Labels, written as a multi-line header.
        let labeled = pb::Commit {
            conflict_labels: vec!["side 1".into(), "base".into(), "side 2".into()],
            ..three.clone()
        };
        let encoded = round_trip(&labeled, Some(&first_tree));
        let text = String::from_utf8_lossy(&encoded.payload).into_owned();
        assert!(text.contains("\njj:conflict-labels side 1\n base\n side 2\njj:trees "));
        // Empty labels survive, including a leading one and all-empty labels.
        for labels in [["", "base", ""], ["", "", ""]] {
            round_trip(
                &pb::Commit {
                    conflict_labels: labels.iter().map(|&label| label.into()).collect(),
                    ..three.clone()
                },
                Some(&first_tree),
            );
        }

        // Five terms, with and without labels, with the empty tree as a term
        // and an empty first tree.
        let empty_tree = format().empty_tree_id;
        let five = pb::Commit {
            root_tree: vec![empty_tree.clone(), t(2), t(3), t(4), empty_tree],
            ..base_commit()
        };
        let encoded = round_trip(&five, Some(&pb::Tree::default()));
        let kinds: Vec<(ObjectKind, usize)> = encoded
            .extra_objects
            .iter()
            .map(|(kind, payload)| (*kind, payload.len()))
            .collect();
        assert_eq!(
            kinds[..2],
            [
                (ObjectKind::File, CONFLICT_README.len()),
                (ObjectKind::Tree, 0)
            ]
        );
        assert_eq!(kinds.len(), 3);
        let (_, tree) = &encoded.extra_objects[2];
        let names: Vec<String> = decode_tree(tree, 20)
            .unwrap()
            .entries
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(
            names,
            [
                ".jjconflict-base-0",
                ".jjconflict-base-1",
                ".jjconflict-side-0",
                ".jjconflict-side-1",
                ".jjconflict-side-2",
                CONFLICT_README_NAME
            ]
        );
        round_trip(
            &pb::Commit {
                conflict_labels: ["a", "b", "c", "d", "e"].map(String::from).to_vec(),
                ..five.clone()
            },
            Some(&pb::Tree::default()),
        );

        // A resolved empty tree is written along with the commit too.
        let encoded = round_trip(
            &pb::Commit {
                root_tree: vec![format().empty_tree_id],
                ..base_commit()
            },
            None,
        );
        assert_eq!(encoded.extra_objects, vec![(ObjectKind::Tree, Vec::new())]);
    }

    #[test]
    fn encode_commit_errors() {
        let encode =
            |commit: pb::Commit| encode_commit(&commit, &format(), Some(&pb::Tree::default()));
        let three = vec![
            id(&"01".repeat(20)),
            id(&"02".repeat(20)),
            id(&"03".repeat(20)),
        ];
        assert!(encode(base_commit()).is_ok());
        assert!(
            encode(pb::Commit {
                parents: vec![],
                ..base_commit()
            })
            .is_err()
        );
        assert!(
            encode(pb::Commit {
                parents: vec![format().root_commit_id, id(&"01".repeat(20))],
                ..base_commit()
            })
            .is_err()
        );
        assert!(
            encode(pb::Commit {
                parents: vec![id("01")],
                ..base_commit()
            })
            .is_err()
        );
        for root_tree in [vec![], three[..2].to_vec(), vec![id("01")]] {
            assert!(
                encode(pb::Commit {
                    root_tree,
                    ..base_commit()
                })
                .is_err()
            );
        }
        assert!(
            encode_commit(
                &pb::Commit {
                    root_tree: three.clone(),
                    ..base_commit()
                },
                &format(),
                None
            )
            .is_err()
        );
        let labels = |labels: &[&str]| pb::Commit {
            root_tree: three.clone(),
            conflict_labels: labels.iter().map(|&l| l.into()).collect(),
            ..base_commit()
        };
        assert!(encode(labels(&["a", "b", "c"])).is_ok());
        assert!(encode(labels(&["a", "b", "c", "d", "e"])).is_err());
        assert!(encode(labels(&["a", "b\n", "c"])).is_err());
        // A single label is a resolved merge, which jj does not write.
        let encoded = encode(labels(&["only"])).unwrap();
        assert!(!encoded.payload.windows(8).any(|w| w == b"jj:confl"));
        for (name, email) in [("a<b", "e"), ("n", "a>b"), ("a\nb", "e")] {
            assert!(
                encode(pb::Commit {
                    author: sig(name, email, 0, 0),
                    ..base_commit()
                })
                .is_err()
            );
        }
        for tz in [6000, -6000, i32::MAX] {
            assert!(
                encode(pb::Commit {
                    committer: sig("a", "b", 0, tz),
                    ..base_commit()
                })
                .is_err()
            );
        }
        assert!(
            encode(pb::Commit {
                author: None,
                ..base_commit()
            })
            .is_err()
        );
    }

    #[test]
    fn encode_trees() {
        let tree = decode_tree(TREE_MODES, 20).unwrap();
        assert_eq!(encode_tree(&tree).unwrap(), TREE_MODES);
        let mut reversed = tree.clone();
        reversed.entries.reverse();
        assert_eq!(encode_tree(&reversed).unwrap(), TREE_MODES);
        assert_eq!(encode_tree(&pb::Tree::default()).unwrap(), b"");

        // Git order: a file "a" sorts before "a.b", a tree "a" (as "a/")
        // after it and before "a0".
        let x = id("ce013625030ba8dba906f756967f9e9ca394464a");
        let order = |entries: Vec<pb::TreeEntry>| -> Vec<String> {
            let payload = encode_tree(&pb::Tree { entries }).unwrap();
            decode_tree(&payload, 20)
                .unwrap()
                .entries
                .into_iter()
                .map(|entry| entry.name)
                .collect()
        };
        assert_eq!(
            order(vec![
                file_entry("a0", x.clone()),
                tree_entry("a", x.clone()),
                file_entry("a.b", x.clone()),
                file_entry("a-b", x.clone()),
            ]),
            ["a-b", "a.b", "a", "a0"]
        );
        assert_eq!(
            order(vec![
                file_entry("a.b", x.clone()),
                file_entry("a", x.clone())
            ]),
            ["a", "a.b"]
        );

        // Invalid trees.
        let reject = |entries: Vec<pb::TreeEntry>| encode_tree(&pb::Tree { entries }).is_err();
        assert!(reject(vec![
            file_entry("a", x.clone()),
            tree_entry("a", x.clone())
        ]));
        for name in ["", ".", "..", "a/b", "a\0b"] {
            assert!(reject(vec![file_entry(name, x.clone())]), "{name:?}");
        }
        assert!(reject(vec![pb::TreeEntry {
            name: "a".into(),
            value: None
        }]));
        assert!(reject(vec![file_entry("a", id("0102"))]));
        assert!(reject(vec![
            file_entry("a", x.clone()),
            file_entry("b", Bytes::from(vec![1; 32]))
        ]));
    }

    #[test]
    fn commit_signatures() {
        let start = COMMIT_SIGNED
            .windows(7)
            .position(|w| w == b"gpgsig ")
            .unwrap();
        let end_marker = b"-----END SSH SIGNATURE-----\n";
        let end = COMMIT_SIGNED
            .windows(end_marker.len())
            .position(|w| w == end_marker)
            .unwrap()
            + end_marker.len();
        let mut data = COMMIT_SIGNED[..start].to_vec();
        data.extend_from_slice(&COMMIT_SIGNED[end..]);
        let sig: Vec<u8> = String::from_utf8(COMMIT_SIGNED[start + 7..end].to_vec())
            .unwrap()
            .replace("\n ", "\n")
            .into_bytes();
        assert!(sig.starts_with(b"-----BEGIN SSH SIGNATURE-----\nU1NI"));
        assert!(sig.ends_with(b"\n-----END SSH SIGNATURE-----\n"));
        assert_eq!(commit_signature(COMMIT_SIGNED).unwrap(), Some((data, sig)));

        assert_eq!(commit_signature(COMMIT_ROOT).unwrap(), None);
        assert_eq!(commit_signature(COMMIT_CONFLICT).unwrap(), None);
        // Like gitoxide, only `gpgsig` counts.
        assert_eq!(
            commit_signature(&commit_with("gpgsig-sha256 x\n y\n")).unwrap(),
            None
        );
        // A single-line signature excludes its newline.
        assert_eq!(
            commit_signature(&commit_with("gpgsig abc\n")).unwrap(),
            Some((commit_with(""), b"abc".to_vec()))
        );

        // A signature added the way jj signs: appended to the headers of the
        // unsigned commit, which is the signed data.
        let unsigned = encode_commit(&base_commit(), &format(), None)
            .unwrap()
            .payload;
        let signature = b"--- JJ-TEST-SIGNATURE ---\nKEY: \nabc\n".to_vec();
        let split = unsigned.windows(2).position(|w| w == b"\n\n").unwrap() + 1;
        let mut signed = unsigned[..split].to_vec();
        write_header(&mut signed, b"gpgsig", &signature);
        signed.extend_from_slice(&unsigned[split..]);
        assert!(
            signed
                .windows(42)
                .any(|w| w == b"gpgsig --- JJ-TEST-SIGNATURE ---\n KEY: \n a")
        );
        assert_eq!(
            commit_signature(&signed).unwrap(),
            Some((unsigned, signature))
        );
        let commit_id = object_id(ObjectKind::Commit, &signed, 20).unwrap();
        assert!(
            decode_commit(&commit_id, &signed, &format())
                .unwrap()
                .signed
        );

        assert!(commit_signature(b"tree x").is_err());
    }
}
