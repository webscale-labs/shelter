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
//! * `author`/`committer`: `JJ_EMPTY_STRING` stands for an empty name or
//!   email.
//! * `signed`: a `gpgsig` or `gpgsig-sha256` header is present.
//!
//! Unknown headers are ignored; they survive transfer because payloads are
//! raw objects.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashSet;

use bytes::Bytes;
use sha1::Digest as _;

use crate::ids::ObjectKind;
use crate::pb;
use crate::pb::tree_entry::Value;

/// Name of the object format implemented by this module.
pub const FORMAT_NAME: &str = "git";

const JJ_TREES_HEADER: &[u8] = b"jj:trees";
const JJ_CONFLICT_LABELS_HEADER: &[u8] = b"jj:conflict-labels";
const CHANGE_ID_HEADER: &[u8] = b"change-id";
const EMPTY_STRING_PLACEHOLDER: &[u8] = b"JJ_EMPTY_STRING";

/// The Git object type that stores objects of `kind`.
pub fn git_type(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Commit => "commit",
        ObjectKind::Tree => "tree",
        ObjectKind::File | ObjectKind::Symlink => "blob",
    }
}

/// Computes the Git object ID of `payload` stored as `kind`. Only SHA-1
/// (`id_len` 20) is supported.
pub fn object_id(kind: ObjectKind, payload: &[u8], id_len: usize) -> Result<Vec<u8>, String> {
    if id_len != 20 {
        return Err(format!("unsupported object id length {id_len}"));
    }
    let mut hasher = sha1::Sha1::new();
    hasher.update(format!("{} {}\0", git_type(kind), payload.len()).as_bytes());
    hasher.update(payload);
    Ok(hasher.finalize().to_vec())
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
pub fn is_tree_entry(entry: &pb::TreeEntry) -> bool {
    matches!(entry.value, Some(Value::TreeId(_)))
}

/// Decodes a raw Git tree body.
///
/// Entries keep the payload's (Git) order. Unsorted or duplicate entries,
/// unknown modes, and names that are empty, `.`, `..`, contain `/` or are not
/// valid UTF-8 are rejected.
pub fn decode_tree(payload: &[u8], id_len: usize) -> Result<pb::Tree, String> {
    let mut entries = Vec::new();
    let mut names: HashSet<&[u8]> = HashSet::new();
    let mut previous: Option<(&[u8], bool)> = None;
    let mut rest = payload;
    while !rest.is_empty() {
        let space = rest
            .iter()
            .position(|&b| b == b' ')
            .ok_or("truncated tree entry mode")?;
        let mode = &rest[..space];
        rest = &rest[space + 1..];
        let nul = rest
            .iter()
            .position(|&b| b == 0)
            .ok_or("truncated tree entry name")?;
        let name_bytes = &rest[..nul];
        rest = &rest[nul + 1..];
        if rest.len() < id_len {
            return Err("truncated tree entry id".into());
        }
        let id = Bytes::copy_from_slice(&rest[..id_len]);
        rest = &rest[id_len..];

        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| format!("tree entry name {name_bytes:?} is not valid UTF-8"))?;
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(format!("invalid tree entry name {name:?}"));
        }
        let value = match mode {
            b"100644" | b"100664" => Value::File(pb::File {
                id,
                executable: false,
            }),
            b"100755" => Value::File(pb::File {
                id,
                executable: true,
            }),
            b"120000" => Value::SymlinkId(id),
            b"40000" | b"040000" => Value::TreeId(id),
            b"160000" => Value::SubmoduleId(id),
            _ => {
                return Err(format!(
                    "tree entry {name:?} has unsupported mode {:?}",
                    String::from_utf8_lossy(mode)
                ));
            }
        };
        let is_tree = matches!(value, Value::TreeId(_));
        if let Some((prev_name, prev_is_tree)) = previous
            && git_name_cmp(prev_name, prev_is_tree, name_bytes, is_tree) != Ordering::Less
        {
            return Err(format!("tree entries are not sorted at {name:?}"));
        }
        if !names.insert(name_bytes) {
            return Err(format!("duplicate tree entry {name:?}"));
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
}

/// Splits a raw commit into headers and message.
fn split_commit(payload: &[u8]) -> Result<(Vec<Header<'_>>, &[u8]), String> {
    let mut headers = Vec::new();
    let mut pos = 0;
    loop {
        if pos == payload.len() {
            return Ok((headers, &[]));
        }
        if payload[pos] == b'\n' {
            return Ok((headers, &payload[pos + 1..]));
        }
        let line_end = |from: usize| {
            payload[from..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|n| from + n)
                .ok_or("truncated commit header")
        };
        let end = line_end(pos)?;
        let line = &payload[pos..end];
        let name_len = line
            .iter()
            .position(|&b| b == b' ')
            .filter(|&n| n > 0)
            .ok_or_else(|| {
                format!(
                    "malformed commit header line {:?}",
                    String::from_utf8_lossy(line)
                )
            })?;
        let name = &line[..name_len];
        let first = &payload[pos + name_len + 1..end];
        pos = end + 1;
        if payload.get(pos) != Some(&b' ') {
            headers.push(Header {
                name,
                value: Cow::Borrowed(first),
                multi_line: false,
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
        });
    }
}

fn decode_hex(text: &[u8]) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let digit = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    text.chunks_exact(2)
        .map(|pair| Some(digit(pair[0])? << 4 | digit(pair[1])?))
        .collect()
}

/// Decodes a `tree`/`parent` header value: exactly `2 * id_len` lower-case
/// hex digits.
fn decode_object_id(value: &[u8], id_len: usize) -> Option<Bytes> {
    if value.len() != 2 * id_len || value.iter().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    decode_hex(value).map(Bytes::from)
}

/// Decodes jj's "reverse hex" (digits `z` to `k` for 0 to 15, either case),
/// as used by the `change-id` header. Returns `None` for odd lengths and
/// invalid digits.
pub fn decode_reverse_hex(text: &[u8]) -> Option<Vec<u8>> {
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

/// Decodes an `author`/`committer` value (`name <email> seconds ±hhmm`).
/// An unparsable time decodes as the epoch in UTC, like jj does.
fn decode_signature(value: &[u8]) -> Result<pb::Signature, String> {
    let bad = |what: &str| {
        format!(
            "malformed signature {:?}: {what}",
            String::from_utf8_lossy(value)
        )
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
    // Only ASCII bytes pass the filter above.
    let time = std::str::from_utf8(&rest[..time_len]).unwrap_or_default();
    let (seconds, offset) = parse_time(time).unwrap_or((0, 0));
    let timestamp_millis = seconds
        .checked_mul(1000)
        .ok_or_else(|| bad("timestamp out of range"))?;

    let text = |bytes: &[u8]| {
        if bytes == EMPTY_STRING_PLACEHOLDER {
            String::new()
        } else {
            String::from_utf8_lossy(bytes).into_owned()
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
/// `committer` headers) are rejected.
pub fn decode_commit(
    id: &[u8],
    payload: &[u8],
    format: &pb::ObjectFormat,
) -> Result<pb::Commit, String> {
    let id_len = format.object_id_length as usize;
    let change_id_len = format.change_id_length as usize;
    if id.len() != id_len {
        return Err(format!(
            "commit id has {} bytes, expected {id_len}",
            id.len()
        ));
    }
    if id_len < change_id_len {
        return Err(format!(
            "change id length {change_id_len} exceeds object id length {id_len}"
        ));
    }
    let (headers, message) = split_commit(payload)?;
    let mut headers = headers.into_iter().peekable();
    let tree_value = expect_header(&mut headers, "tree")?;
    let tree = decode_object_id(&tree_value, id_len).ok_or("malformed tree header")?;
    let mut parents = Vec::new();
    while headers.peek().is_some_and(|h| h.name == b"parent") {
        let header = headers.next().unwrap();
        let parent = (!header.multi_line)
            .then(|| decode_object_id(&header.value, id_len))
            .flatten()
            .ok_or("malformed parent header")?;
        parents.push(parent);
    }
    let author = decode_signature(&expect_header(&mut headers, "author")?)?;
    let committer = decode_signature(&expect_header(&mut headers, "committer")?)?;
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

    let (root_tree, extra_trees) = match find(JJ_TREES_HEADER) {
        None => (vec![tree], Vec::new()),
        Some(value) => {
            let terms = value
                .split(|&b| b == b' ')
                .map(|hex| {
                    decode_hex(hex)
                        .filter(|id| id.len() == id_len)
                        .map(Bytes::from)
                })
                .collect::<Option<Vec<_>>>()
                .ok_or("invalid jj:trees header")?;
            if terms.len() == 1 || terms.len().is_multiple_of(2) {
                return Err(format!("jj:trees header has {} terms", terms.len()));
            }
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
            let value = std::str::from_utf8(value)
                .map_err(|_| "jj:conflict-labels header is not valid UTF-8")?;
            let labels: Vec<String> = value.split_terminator('\n').map(str::to_owned).collect();
            if labels.len().is_multiple_of(2) {
                return Err(format!(
                    "jj:conflict-labels header has {} labels",
                    labels.len()
                ));
            }
            let labeled = labels.len() > 1 && labels.iter().any(|label| !label.is_empty());
            if labeled && labels.len() != root_tree.len() {
                return Err(format!(
                    "jj:conflict-labels header has {} labels for {} trees",
                    labels.len(),
                    root_tree.len()
                ));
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

    Ok(pb::Commit {
        parents,
        root_tree,
        extra_trees,
        conflict_labels,
        change_id: Bytes::from(change_id),
        description: String::from_utf8_lossy(message).into_owned(),
        author: Some(author),
        committer: Some(committer),
        signed,
    })
}

/// Takes the next header, which must be the single-line header `name`.
fn expect_header<'a>(
    headers: &mut impl Iterator<Item = Header<'a>>,
    name: &str,
) -> Result<Cow<'a, [u8]>, String> {
    match headers.next() {
        Some(header) if header.name == name.as_bytes() && !header.multi_line => Ok(header.value),
        Some(header) => Err(format!(
            "expected {name:?} header, found {:?}",
            String::from_utf8_lossy(header.name)
        )),
        None => Err(format!("missing {name:?} header")),
    }
}

#[cfg(test)]
mod tests {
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

    fn format() -> pb::ObjectFormat {
        pb::ObjectFormat {
            name: FORMAT_NAME.into(),
            object_id_length: 20,
            change_id_length: 16,
            root_commit_id: Bytes::from(vec![0; 20]),
            root_change_id: Bytes::from(vec![0; 16]),
            empty_tree_id: id("4b825dc642cb6eb9a060e54bf8d69288fbee4904"),
        }
    }

    fn encode_reverse_hex(bytes: &[u8]) -> String {
        const DIGITS: &[u8; 16] = b"zyxwvutsrqponmlk";
        bytes
            .iter()
            .flat_map(|b| [DIGITS[usize::from(b >> 4)], DIGITS[usize::from(b & 15)]])
            .map(char::from)
            .collect()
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
        // Modes.
        assert!(decode_tree(&raw_tree(&[("100664", "x")]), 20).is_ok());
        assert!(decode_tree(&raw_tree(&[("040000", "x")]), 20).is_ok());
        assert!(decode_tree(&raw_tree(&[("100600", "x")]), 20).is_err());
        assert!(decode_tree(&raw_tree(&[("644", "x")]), 20).is_err());
        // Names.
        for name in ["", ".", "..", "a/b"] {
            assert!(decode_tree(&raw_tree(&[("100644", name)]), 20).is_err());
        }
        let mut non_utf8 = b"100644 \xff\0".to_vec();
        non_utf8.extend_from_slice(&[7; 20]);
        assert!(decode_tree(&non_utf8, 20).is_err());
        // Truncation.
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
              committer A <a@b> 1 +0000\n",
        )
        .unwrap();
        assert_eq!(commit.description, "");

        // Unparsable times decode as the epoch, like jj.
        let commit = decode(
            b"tree ade4496f7829947054a03060127e2eeb3e4286a4\n\
              author A <a@b> soon\n\
              committer A <a@b> 12 +0x00\n\n",
        )
        .unwrap();
        let author = commit.author.unwrap();
        assert_eq!((author.timestamp_millis, author.tz_offset_minutes), (0, 0));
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
        let sig = "author A <a@b> 1 +0000\ncommitter A <a@b> 1 +0000\n";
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
        // Bad ids.
        assert!(decode(format!("tree {}\n{sig}", "A".repeat(40)).as_bytes()).is_err());
        assert!(decode(format!("tree abc\n{sig}").as_bytes()).is_err());
        assert!(decode(format!("{tree}parent xyz\n{sig}").as_bytes()).is_err());
        // Bad signature.
        assert!(
            decode(format!("{tree}author A a@b 1 +0000\ncommitter A <a@b> 1 +0000\n").as_bytes())
                .is_err()
        );
        // Truncated header line and header without a value separator.
        assert!(decode(format!("{tree}{sig}foo bar").as_bytes()).is_err());
        assert!(decode(format!("{tree}{sig}foo\n\nmsg").as_bytes()).is_err());
        // Wrong commit id length.
        assert!(decode_commit(&[1; 19], COMMIT_ROOT, &format()).is_err());
        // Truncated real commits never panic.
        for len in 0..COMMIT_CONFLICT.len() {
            let _ = decode(&COMMIT_CONFLICT[..len]);
        }
    }
}
