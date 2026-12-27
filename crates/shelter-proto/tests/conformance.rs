//! Checks this crate against the language-neutral conformance fixtures in
//! `conformance/` at the repository root. See `conformance/README.md` for
//! the file schemas and the error-class vocabulary.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;

use bytes::Bytes;
use serde_json::Value;
use serde_json::json;
use shelter_proto::ObjectKind;
use shelter_proto::git;
use shelter_proto::git::DecodeCommitError;
use shelter_proto::git::DecodeTreeError;
use shelter_proto::http;
use shelter_proto::pack::Encoding;
use shelter_proto::pack::Malformed;
use shelter_proto::pack::OwnedFrame;
use shelter_proto::pack::PackDecoder;
use shelter_proto::pack::PackError;
use shelter_proto::pack::PackReader;
use shelter_proto::pack::PayloadError;
use shelter_proto::pb;
use shelter_proto::pb::tree_entry::Value as EntryValue;
use shelter_proto::refs::RefTargetError;
use shelter_proto::refs::validate_ref_target;
use shelter_proto::varint;

fn load(file: &str) -> Vec<Value> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../conformance")
        .join(file);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{path:?}: {err}"));
    let cases: Vec<Value> =
        serde_json::from_str(&text).unwrap_or_else(|err| panic!("{path:?}: {err}"));
    let mut names = HashSet::new();
    for case in &cases {
        let name = str_field(case, "name");
        assert!(
            names.insert(name.to_owned()),
            "{file}: duplicate case name {name:?}"
        );
        assert!(
            !str_field(case, "description").is_empty(),
            "{file}: case {name:?} has no description"
        );
    }
    cases
}

fn str_field<'a>(case: &'a Value, key: &str) -> &'a str {
    case[key]
        .as_str()
        .unwrap_or_else(|| panic!("field {key:?} missing or not a string in {case}"))
}

fn hex_field(case: &Value, key: &str) -> Vec<u8> {
    hex::decode(str_field(case, key)).unwrap_or_else(|err| panic!("field {key:?}: {err}"))
}

/// Runs `check` on every case and fails with the list of failing cases.
fn run_all(file: &str, check: impl Fn(&Value) -> Result<(), String>) {
    let cases = load(file);
    assert!(!cases.is_empty(), "{file} has no cases");
    let failures: Vec<String> = cases
        .iter()
        .filter_map(|case| {
            check(case)
                .err()
                .map(|err| format!("{}: {err}", str_field(case, "name")))
        })
        .collect();
    assert!(
        failures.is_empty(),
        "{} of {} cases in {file} failed:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}

fn expect_eq(what: &str, actual: &Value, expected: &Value) -> Result<(), String> {
    if actual == expected {
        Ok(())
    } else {
        Err(format!("{what}: expected {expected}, got {actual}"))
    }
}

fn varint_error_class(err: varint::DecodeError) -> &'static str {
    match err {
        varint::DecodeError::Truncated => "truncated",
        varint::DecodeError::Malformed => "malformed",
    }
}

#[test]
fn varint() {
    run_all("varint.json", |case| {
        let bytes = hex_field(case, "bytes");
        match case.get("error") {
            Some(error) => match varint::decode(&bytes) {
                Ok(decoded) => Err(format!("decoded {decoded:?}, expected {error}")),
                Err(err) => expect_eq("error", &json!(varint_error_class(err)), error),
            },
            None => {
                let value: u64 = str_field(case, "value")
                    .parse()
                    .map_err(|e| format!("{e}"))?;
                let consumed = case["consumed"].as_u64().unwrap() as usize;
                let mut encoded = Vec::new();
                varint::encode(value, &mut encoded);
                if encoded != bytes[..consumed] {
                    return Err(format!("encode gave {}", hex::encode(&encoded)));
                }
                if varint::encoded_len(value) != consumed {
                    return Err("encoded_len disagrees".into());
                }
                match varint::decode(&bytes) {
                    Ok(decoded) if decoded == (value, consumed) => Ok(()),
                    other => Err(format!("decode gave {other:?}")),
                }
            }
        }
    });
}

#[test]
fn names() {
    run_all("names.json", |case| {
        let input = str_field(case, "input");
        let valid = match str_field(case, "kind") {
            "ref_name" => http::is_valid_ref_name(input),
            "project_path" => http::is_valid_project_path(input),
            other => return Err(format!("unknown kind {other}")),
        };
        expect_eq("valid", &json!(valid), &case["valid"])
    });
}

fn ref_target_error_class(err: RefTargetError) -> &'static str {
    match err {
        RefTargetError::NoTerms => "no_terms",
        RefTargetError::EvenTermCount(_) => "even_term_count",
        RefTargetError::AllTermsEmpty => "all_terms_empty",
        RefTargetError::BadTermLength { .. } => "bad_term_length",
    }
}

fn ref_target_outcome(terms: &[Vec<u8>], id_len: usize) -> Value {
    let target = pb::RefTarget {
        terms: terms.iter().cloned().map(Bytes::from).collect(),
    };
    match validate_ref_target(&target, id_len) {
        Err(err) => json!({ "error": ref_target_error_class(err) }),
        Ok(()) => json!({
            "resolved": target.as_normal().is_some(),
            "added_ids": target.added_ids().map(hex::encode).collect::<Vec<_>>(),
        }),
    }
}

#[test]
fn ref_targets() {
    run_all("ref_targets.json", |case| {
        let terms: Vec<Vec<u8>> = case["terms"]
            .as_array()
            .unwrap()
            .iter()
            .map(|term| hex::decode(term.as_str().unwrap()).unwrap())
            .collect();
        let id_len = case["object_id_length"].as_u64().unwrap() as usize;
        let actual = ref_target_outcome(&terms, id_len);
        let expected = match case.get("error") {
            Some(error) => json!({ "error": error }),
            None => json!({ "resolved": case["resolved"], "added_ids": case["added_ids"] }),
        };
        expect_eq("outcome", &actual, &expected)
    });
}

fn git_format() -> pb::ObjectFormat {
    pb::ObjectFormat {
        name: git::FORMAT_NAME.into(),
        object_id_length: 20,
        change_id_length: 16,
        root_commit_id: Bytes::from(vec![0; 20]),
        root_change_id: Bytes::from(vec![0; 16]),
        empty_tree_id: Bytes::from(
            hex::decode("4b825dc642cb6eb9a060e54bf8d69288fbee4904").unwrap(),
        ),
    }
}

fn kind_from_name(name: &str) -> ObjectKind {
    ObjectKind::from_name(name).unwrap_or_else(|| panic!("unknown kind {name:?}"))
}

fn tree_error_class(err: &DecodeTreeError) -> &'static str {
    match err {
        DecodeTreeError::TruncatedMode => "truncated_tree_entry_mode",
        DecodeTreeError::TruncatedName => "truncated_tree_entry_name",
        DecodeTreeError::TruncatedId => "truncated_tree_entry_id",
        DecodeTreeError::NameNotUtf8(_) => "tree_entry_name_not_utf8",
        DecodeTreeError::InvalidName(_) => "invalid_tree_entry_name",
        DecodeTreeError::UnsupportedMode { .. } => "unsupported_tree_entry_mode",
        DecodeTreeError::NotSorted(_) => "tree_entries_not_sorted",
        DecodeTreeError::Duplicate(_) => "duplicate_tree_entry",
    }
}

fn tree_outcome(payload: &[u8]) -> Value {
    match git::decode_tree(payload, 20) {
        Err(err) => json!({ "error": tree_error_class(&err) }),
        Ok(tree) => {
            let entries: Vec<Value> = tree
                .entries
                .iter()
                .map(|entry| {
                    let (kind, id) = match entry.value.as_ref().unwrap() {
                        EntryValue::File(file) if file.executable => ("executable_file", &file.id),
                        EntryValue::File(file) => ("file", &file.id),
                        EntryValue::SymlinkId(id) => ("symlink", id),
                        EntryValue::TreeId(id) => ("tree", id),
                        EntryValue::SubmoduleId(id) => ("submodule", id),
                    };
                    json!({ "name": entry.name, "type": kind, "id": hex::encode(id) })
                })
                .collect();
            json!({ "entries": entries })
        }
    }
}

fn commit_error_class(err: &DecodeCommitError) -> &'static str {
    match err {
        DecodeCommitError::TruncatedHeader => "truncated_commit_header",
        DecodeCommitError::MalformedHeaderLine(_) => "malformed_commit_header_line",
        DecodeCommitError::UnexpectedHeader { .. } => "unexpected_header",
        DecodeCommitError::MissingHeader(_) => "missing_header",
        DecodeCommitError::MalformedTree => "malformed_tree_header",
        DecodeCommitError::MalformedParent => "malformed_parent_header",
        DecodeCommitError::RootParent => "root_parent",
        DecodeCommitError::MalformedEncoding => "malformed_encoding_header",
        DecodeCommitError::MissingSeparator => "missing_commit_separator",
        DecodeCommitError::TimestampOutOfRange(_) => "timestamp_out_of_range",
        DecodeCommitError::MalformedSignature { .. } => "malformed_signature",
        DecodeCommitError::InvalidJjTrees => "invalid_jj_trees",
        DecodeCommitError::JjTreesTermCount(_) => "jj_trees_term_count",
        DecodeCommitError::ConflictLabelsNotUtf8 => "conflict_labels_not_utf8",
        DecodeCommitError::ConflictLabelsMismatch { .. } => "conflict_labels_mismatch",
        DecodeCommitError::ConflictLabelsEvenCount(_) => "conflict_labels_even_count",
        DecodeCommitError::IdLength { .. } | DecodeCommitError::ChangeIdTooLong { .. } => {
            panic!("the fixtures' commit ids and format are valid: {err}")
        }
    }
}

fn signature_json(signature: &Option<pb::Signature>) -> Value {
    let signature = signature.as_ref().unwrap();
    json!({
        "name": signature.name,
        "email": signature.email,
        "timestamp_millis": signature.timestamp_millis,
        "tz_offset_minutes": signature.tz_offset_minutes,
    })
}

fn commit_outcome(id: &[u8], payload: &[u8]) -> Value {
    let hexes = |ids: &[Bytes]| ids.iter().map(hex::encode).collect::<Vec<_>>();
    match git::decode_commit(id, payload, &git_format()) {
        Err(err) => json!({ "error": commit_error_class(&err) }),
        Ok(commit) => json!({ "commit": {
            "parents": hexes(&commit.parents),
            "root_tree": hexes(&commit.root_tree),
            "extra_trees": hexes(&commit.extra_trees),
            "conflict_labels": commit.conflict_labels,
            "change_id": hex::encode(&commit.change_id),
            "description": commit.description,
            "author": signature_json(&commit.author),
            "committer": signature_json(&commit.committer),
            "signed": commit.signed,
        }}),
    }
}

/// The expected outcome of an `objects.json` case: its `error` or result
/// field.
fn expected_outcome(case: &Value, result_key: &str) -> Value {
    match case.get("error") {
        Some(error) => json!({ "error": error }),
        None => json!({ result_key: case[result_key] }),
    }
}

#[test]
fn objects() {
    run_all("objects.json", |case| {
        let payload = hex_field(case, "payload");
        match str_field(case, "type") {
            "object_id" => {
                let kind = kind_from_name(str_field(case, "kind"));
                let id = git::object_id(kind, &payload, 20).map_err(|err| err.to_string())?;
                expect_eq("id", &json!(hex::encode(id)), &case["id"])
            }
            "tree" => expect_eq(
                "tree",
                &tree_outcome(&payload),
                &expected_outcome(case, "entries"),
            ),
            "commit" => {
                let id = hex_field(case, "id");
                let computed = git::object_id(ObjectKind::Commit, &payload, 20)
                    .map_err(|err| err.to_string())?;
                if computed != id {
                    return Err(format!(
                        "id is not the hash of the payload ({})",
                        hex::encode(computed)
                    ));
                }
                expect_eq(
                    "commit",
                    &commit_outcome(&id, &payload),
                    &expected_outcome(case, "commit"),
                )
            }
            other => Err(format!("unknown type {other}")),
        }
    });
}

fn encoding_name(encoding: Encoding) -> &'static str {
    match encoding {
        Encoding::Raw => "raw",
        Encoding::Zstd => "zstd",
        Encoding::ZstdDelta => "zstd-delta",
    }
}

fn pack_error(err: &PackError) -> Value {
    let class = match err {
        PackError::BadMagic => "bad_magic",
        PackError::UnsupportedVersion(_) => "unsupported_version",
        PackError::Truncated => "truncated",
        PackError::ChecksumMismatch => "checksum_mismatch",
        PackError::CountMismatch { .. } => "count_mismatch",
        PackError::TooLarge { .. } => "too_large",
        PackError::Decode {
            source: PayloadError::MissingBase,
            ..
        } => "missing_delta_base",
        PackError::Decode { .. } => "decode_error",
        PackError::Aborted { code, message } => {
            return json!({ "class": "aborted", "code": code, "message": message });
        }
        PackError::Malformed(malformed) => match malformed {
            Malformed::UnknownFlags(_) => "unknown_flags",
            Malformed::UnknownKind(_) => "unknown_kind",
            Malformed::UnknownEncoding(_) => "unknown_encoding",
            Malformed::EmptyId => "empty_id",
            Malformed::InvalidDeltaBase { .. } => "invalid_delta_base",
            Malformed::RawSizeMismatch { .. } => "raw_size_mismatch",
            Malformed::InvalidVarint => "invalid_varint",
            Malformed::DataAfterEnd => "data_after_end",
            Malformed::DataAfterTrailer => "data_after_trailer",
            Malformed::AbortRecordTooLarge(_) | Malformed::AbortRecord(_) => {
                "malformed_abort_record"
            }
            Malformed::TrailingBytes | Malformed::ExpectedFrame => {
                panic!("only single-frame parsing reports {err}")
            }
        },
        PackError::Compress(message) => panic!("compression error while decoding: {message}"),
    };
    json!({ "class": class })
}

/// Resolves delta bases and decodes frames the way a receiver does: a base
/// is an earlier frame of the same pack or one of the case's `bases`, looked
/// up by `(kind, id)`.
struct FrameDecoder {
    known: HashMap<(ObjectKind, Vec<u8>), Vec<u8>>,
    max_size: u64,
}

impl FrameDecoder {
    fn new(bases: &[(ObjectKind, Vec<u8>, Vec<u8>)], max_size: u64) -> Self {
        let known = bases
            .iter()
            .map(|(kind, id, payload)| ((*kind, id.clone()), payload.clone()))
            .collect();
        Self { known, max_size }
    }

    fn decode(&mut self, frame: &OwnedFrame) -> Result<Value, PackError> {
        let base = frame
            .base
            .as_ref()
            .and_then(|base| self.known.get(&(frame.kind, base.to_vec())));
        let payload = frame.decode(base.map(Vec::as_slice), self.max_size)?;
        let mut out = json!({
            "kind": frame.kind.name(),
            "encoding": encoding_name(frame.encoding),
            "id": hex::encode(&frame.id),
            "payload": hex::encode(&payload),
        });
        if let Some(base) = &frame.base {
            out["base"] = json!(hex::encode(base));
        }
        self.known
            .entry((frame.kind, frame.id.to_vec()))
            .or_insert(payload);
        Ok(out)
    }
}

/// The result of streaming a pack through [`PackDecoder`].
#[derive(Debug, PartialEq)]
struct StreamOutcome {
    frames: Vec<Value>,
    /// `(checksum hex, object count)` or the error.
    result: Result<(String, u64), Value>,
}

/// Feeds `pack` to a [`PackDecoder`] in chunks of `chunk` bytes, decoding
/// every frame as soon as it is complete.
fn stream_pack(
    pack: &[u8],
    abort_records: bool,
    chunk: usize,
    mut frames: FrameDecoder,
) -> StreamOutcome {
    let mut decoder = if abort_records {
        PackDecoder::with_abort_records()
    } else {
        PackDecoder::new()
    };
    let mut out = Vec::new();
    let mut run = || -> Result<(String, u64), PackError> {
        for piece in pack.chunks(chunk.max(1)) {
            decoder.push(piece);
            while let Some(frame) = decoder.next_frame()? {
                out.push(frames.decode(&frame)?);
            }
        }
        if pack.is_empty() {
            decoder.next_frame()?;
        }
        std::mem::take(&mut decoder).finish()
    };
    let result = run().map_err(|err| pack_error(&err));
    StreamOutcome {
        frames: out,
        result,
    }
}

/// Reads `pack` with the whole-buffer [`PackReader`], decoding every frame.
fn read_pack(pack: &[u8], mut frames: FrameDecoder) -> Result<(Vec<Value>, String), Value> {
    let mut run = || -> Result<(Vec<Value>, String), PackError> {
        let mut reader = PackReader::new(pack)?;
        let mut out = Vec::new();
        while let Some(located) = reader.next_frame()? {
            out.push(frames.decode(&OwnedFrame::from(&located.frame))?);
        }
        Ok((out, hex::encode(reader.checksum())))
    };
    run().map_err(|err| pack_error(&err))
}

fn case_bases(case: &Value) -> Vec<(ObjectKind, Vec<u8>, Vec<u8>)> {
    case["bases"]
        .as_array()
        .map(|bases| {
            bases
                .iter()
                .map(|base| {
                    (
                        kind_from_name(str_field(base, "kind")),
                        hex_field(base, "id"),
                        hex_field(base, "payload"),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn packs() {
    run_all("packs.json", |case| {
        let pack = hex_field(case, "pack");
        let abort_records = match str_field(case, "mode") {
            "plain" => false,
            "abort_records" => true,
            other => return Err(format!("unknown mode {other}")),
        };
        let max_size = case["max_object_size"]
            .as_u64()
            .ok_or("max_object_size missing")?;
        let bases = case_bases(case);
        let decoder = || FrameDecoder::new(&bases, max_size);

        // Streaming, all at once and one byte at a time.
        for chunk in [pack.len(), 1] {
            let outcome = stream_pack(&pack, abort_records, chunk, decoder());
            let what = |field: &str| format!("{field} (streaming, {chunk}-byte chunks)");
            match case.get("error") {
                Some(error) => {
                    let actual = outcome.result.err().unwrap_or(Value::Null);
                    expect_eq(&what("error"), &actual, error)?;
                    if let Some(frames) = case.get("frames") {
                        expect_eq(&what("frames"), &json!(outcome.frames), frames)?;
                    }
                }
                None => {
                    let (checksum, count) = outcome.result.map_err(|err| what(&err.to_string()))?;
                    expect_eq(&what("frames"), &json!(outcome.frames), &case["frames"])?;
                    expect_eq(&what("checksum"), &json!(checksum), &case["checksum"])?;
                    expect_eq(&what("object_count"), &json!(count), &case["object_count"])?;
                }
            }
        }

        // Whole-buffer reading (uploads), for plain packs only.
        if !abort_records {
            match (read_pack(&pack, decoder()), case.get("error")) {
                (Ok((frames, checksum)), None) => {
                    expect_eq("frames (whole buffer)", &json!(frames), &case["frames"])?;
                    expect_eq(
                        "checksum (whole buffer)",
                        &json!(checksum),
                        &case["checksum"],
                    )?;
                }
                (Ok(_), Some(error)) => {
                    return Err(format!(
                        "whole-buffer reader accepted the pack, expected {error}"
                    ));
                }
                (Err(err), None) => return Err(format!("whole-buffer reader failed with {err}")),
                (Err(err), Some(error)) => {
                    let accepted: Vec<&Value> = std::iter::once(&error["class"])
                        .chain(
                            case["also_accepted_errors"]
                                .as_array()
                                .into_iter()
                                .flatten(),
                        )
                        .collect();
                    if !accepted.contains(&&err["class"]) {
                        return Err(format!(
                            "whole-buffer reader failed with {err}, expected one of {accepted:?}"
                        ));
                    }
                }
            }
        }
        Ok(())
    });
}
