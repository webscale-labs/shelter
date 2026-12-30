# Shelter protocol conformance fixtures

Language-neutral test vectors for the Shelter sync protocol
([`docs/protocol/specification.md`](../docs/protocol/specification.md)). A
reimplementation loads these files and checks itself against them. The Rust
runners in this repository keep them true:

| File | Runner |
| --- | --- |
| `varint.json`, `names.json`, `ref_targets.json`, `objects.json`, `packs.json` | `cargo nextest run -p shelter-proto --test conformance` |
| `push.json` | `cargo nextest run -p shelter-server tests::conformance` |

## Conventions

* Every file is a JSON array with one case per element.
* Every case has a `name`, unique within its file, and a short
  `description` of what it tests.
* Binary data is a lower-case hex string. Large integers that may exceed
  2^53 (varint values) are decimal strings. All other numbers are JSON
  numbers.
* The object format is always `git` (spec §2.2): 20-byte object IDs,
  16-byte change IDs, root commit = 20 zero bytes, empty tree
  `4b825dc642cb6eb9a060e54bf8d69288fbee4904`.
* A case expects either success (result fields) or an `error`. Errors are
  named by the **error classes** below, never by message text. Matching on
  a class is the contract; how an implementation phrases its messages is
  not.
* Fields not described here may be added later. Ignore unknown fields.

## `varint.json` (spec §1.1)

| Field | Meaning |
| --- | --- |
| `bytes` | Input bytes. |
| `value` | Success: the decoded value, as a decimal string. |
| `consumed` | Success: how many bytes the varint occupies. `bytes` may continue after it; those bytes are not part of the varint. |
| `error` | Failure: `truncated` or `malformed`. |

Check: decode `bytes`; on success it yields `(value, consumed)` and
encoding `value` yields exactly `bytes[0:consumed]`.

Classes: `truncated` = fewer than 10 bytes, all with the continuation bit
(including no bytes at all), so more data could complete it. `malformed` =
non-minimal, overflowing, or 10 continuation bytes.

## `names.json` (spec §2.9, §2.10)

| Field | Meaning |
| --- | --- |
| `kind` | `ref_name` (bookmark or tag name) or `project_path`. |
| `input` | The name, as a JSON string (UTF-8). |
| `valid` | Whether it is accepted. |

## `ref_targets.json` (spec §2.11)

| Field | Meaning |
| --- | --- |
| `object_id_length` | Always 20. |
| `terms` | The `RefTarget.terms` of a **set** target. `""` is an empty (absent) term. |
| `resolved`, `added_ids` | Success: whether the target has exactly one non-empty term, and its non-empty terms at even indices. |
| `error` | Failure class. |

Classes, in the order they are checked: `no_terms`, `even_term_count`,
`all_terms_empty` (must be an unset field instead), `bad_term_length`.

## `objects.json` (spec §2.3, §2.5, §2.6)

Each case has a `type` and a `payload` (the raw Git object body):

* `object_id`: `kind` (`commit`, `tree`, `file`, `symlink`) and the
  expected `id`.
* `tree`: either `entries` or `error`. Each entry is
  `{name, type, id}` with `type` one of `file`, `executable_file`,
  `symlink`, `tree`, `submodule` (spec §2.5.2), in payload order.
* `commit`: `id` (the commit's real object ID, which the synthetic change
  ID derives from) and either `commit` or `error`. `commit` holds the
  derived jj metadata of spec §2.6.5:

  ```text
  parents, root_tree, extra_trees     arrays of hex IDs
  conflict_labels                     array of strings
  change_id                           hex (16 bytes; not reverse hex)
  description                         string (lossy UTF-8)
  author, committer                   {name, email, timestamp_millis, tz_offset_minutes}
  signed                              bool
  ```

Tree error classes (spec §2.5.3): `truncated_tree_entry_mode`,
`truncated_tree_entry_name`, `truncated_tree_entry_id`,
`tree_entry_name_not_utf8`, `invalid_tree_entry_name`,
`unsupported_tree_entry_mode`, `tree_entries_not_sorted`,
`duplicate_tree_entry`. Entries are checked left to right, each in that
order: an entry that both repeats a name and is out of order is
`tree_entries_not_sorted`.

Commit error classes (spec §2.6):

| Class | Cause |
| --- | --- |
| `truncated_commit_header` | A header or continuation line without a final LF. |
| `malformed_commit_header_line` | A header line without a space, or starting with one. |
| `missing_header` | The payload ends before `tree`, `author` or `committer`. |
| `unexpected_header` | `tree`, `author` or `committer` is not where it must be, or is multi-line. |
| `malformed_tree_header` | `tree` is not exactly 40 lower-case hex digits. |
| `malformed_parent_header` | Same for a `parent` header, or a multi-line `parent`. |
| `root_parent` | A `parent` header names the root commit (20 zero bytes). |
| `malformed_encoding_header` | An `encoding` header right after `committer` has several lines. |
| `missing_commit_separator` | No empty line follows the headers. |
| `malformed_signature` | `author`/`committer` lacks `>` or `<`, or has other bytes after the email than `+ - 0-9`, space and tab. |
| `timestamp_out_of_range` | `seconds × 1000` overflows a signed 64-bit integer. |
| `invalid_jj_trees` | A `jj:trees` term is not hex of 20 bytes. |
| `jj_trees_term_count` | `jj:trees` has 1 or an even number of terms. |
| `conflict_labels_not_utf8` | `jj:conflict-labels` is not UTF-8. |
| `conflict_labels_even_count` | An even number of labels. |
| `conflict_labels_mismatch` | Several labels, some non-empty, but not one per `root_tree` term. |

## `packs.json` (spec §3)

| Field | Meaning |
| --- | --- |
| `mode` | `plain`: an ordinary pack reader (uploads, inline pushes, stored packs). `abort_records`: a fetch-response reader that negotiated the `abort-record` capability, so `0xFF varint(len) shelter.v1.Error` may replace the end record and trailer. |
| `max_object_size` | The decoded-size limit to apply to frames, in bytes. The server's is 536870912 (512 MiB). |
| `bases` | Optional. Objects the receiver already has (`{kind, id, payload}`), usable as delta bases. |
| `pack` | The complete input. |
| `frames` | Success: every frame in order, as `{kind, encoding, id, base?, payload}` where `encoding` is `raw`, `zstd` or `zstd-delta`, `base` is present only for `zstd-delta`, and `payload` is the decoded payload. For `aborted` errors: the frames delivered before the abort record. |
| `object_count`, `checksum` | Success: the end record's count and the hex trailer. |
| `error` | Failure: `{class}`, plus `code` and `message` (the `Error` it carries) for `aborted`. |
| `also_accepted_errors` | Optional. Other classes a whole-buffer reader may report for the same input, because it checks in a different order (see below). |

How to run a case: read the pack and decode every frame's payload as soon as
the frame is read. A delta base is looked up by `(kind, base_id)` among the
earlier frames of the same pack and the case's `bases`; a base that only
appears later, or only under another kind, is missing. Then finish the pack
(end record, count, trailer, nothing after it).

`error.class` is what a **streaming** reader reports when it consumes the
bytes in order (spec §3.7): the header, then each frame, then the end
record, then the trailer. A reader that first checks the length and the
trailer of a complete buffer (like the reference `PackReader`, and the
server for uploads) may report one of `also_accepted_errors` instead. Each
invalid pack contains exactly one defect, and its trailer is correct unless
the trailer is the defect, so check order matters only for the cases that
list alternatives.

Pack error classes:

| Class | Cause | Server code |
| --- | --- | --- |
| `bad_magic` | Not `SHPK` (a short input that already differs counts). | `bad_pack` |
| `unsupported_version` | Version byte other than 1. | `bad_pack` |
| `unknown_flags` | Non-zero flags byte. | `bad_pack` |
| `truncated` | Input ends before the pack is complete (including an empty input). | `bad_pack` |
| `invalid_varint` | A non-minimal or overflowing varint. | `bad_pack` |
| `unknown_kind` | Kind byte other than 0–4 (`0xFF` included, unless abort records are enabled). | `bad_pack` |
| `unknown_encoding` | Encoding byte other than 0–2. | `bad_pack` |
| `empty_id` | Zero-length object ID. | `bad_pack` |
| `invalid_delta_base` | Empty base ID, or base ID equal to the ID. | `bad_pack` |
| `raw_size_mismatch` | Raw frame whose data length differs from `size`. | `bad_pack` |
| `count_mismatch` | End record count differs from the frames read. | `bad_pack` |
| `checksum_mismatch` | The trailer is not the BLAKE3 of what precedes it. | `bad_pack` |
| `data_after_end` | Bytes between the end record and the trailer (whole-buffer readers; a streaming reader sees `checksum_mismatch`). | `bad_pack` |
| `data_after_trailer` | Bytes after the trailer. | `bad_pack` |
| `too_large` | `size` exceeds `max_object_size`; reported before decompressing. | `bad_pack` |
| `decode_error` | zstd data that is not exactly one valid frame, declares a window larger than 2^27, decompresses to a length other than `size`, or fails its content checksum (e.g. wrong base). | `bad_pack` |
| `missing_delta_base` | The delta base is not available. | `missing_delta_base` |
| `aborted` | An abort record (abort-record mode only). | n/a (fetch only) |
| `malformed_abort_record` | Abort record longer than 1 MiB, or not a protobuf `Error`. | n/a (fetch only) |

## `push.json` (spec §5.10, §5.11)

Each case runs against a **fresh server** with one project,
`alice/demo`, created with the `git` format and nothing pushed. Run
`setup` (if present) and then `steps` in order; every step's expectation
must hold, setup steps included.

Every request carries an API token (spec §7.2) of a caller who may do
everything the cases do: a server administrator, or the owner of `alice/demo`
with direct admin pushes allowed on its default bookmark `main` and no
signature rule (§5.11.6b); the reference runner uses a server administrator.
The fixtures don't cover authorization; the reference server's Rust tests do.

| Field | Meaning |
| --- | --- |
| `objects` | The objects the case's packs contain, as `{label, kind, id, payload}`, for reading and debugging. Requests carry complete pack bytes, so you need not build packs yourself. |
| `setup`, `steps` | Arrays of steps. |

Steps (`op`):

* `upload`: `POST /api/shelter/v1/projects/alice/demo/packs` with body `pack`
  (hex) and one `?base=` per entry of `bases`. `save_as` names the returned
  `pack_id` for later steps. On success `expect` holds `status: 200`,
  `pack_id_empty` (whether `pack_id` is `""`), `objects_received`,
  `objects_stored`, `commits_stored`.
* `push`: `POST …/push` with a `PushRequest` built from `request`:
  `packs`, `pack` (hex inline pack; absent = empty), `bookmarks`, `tags`,
  `proposals` (arrays of `{name, expected, new_target, force}`; `expected` and
  `new_target` are `null` for an **unset** field or an array of hex terms
  for a set `RefTarget`, so `[]` is a set target with no terms; `force`
  defaults to false). On a `200`, `expect` holds `accepted`, `message`,
  `results` (each `{name, kind, outcome, actual, message}`, `kind` being the
  `RefKind` name (`BOOKMARK`, `TAG`, `PROPOSAL`), `outcome` the
  `RefUpdateResult.Outcome` name and `actual` encoded like targets) and, for
  accepted pushes only, `op_seq`. The project has no proposal refs and the
  caller may update none, so a proposal update is always `INVALID`.
* `view`: `GET …/view`. `expect` holds `op_seq` and
  `bookmarks`/`tags`/`proposals` as objects mapping each name to its target
  terms.
* `has`: `POST …/has` with `commit_ids`. `expect.bitmap` is the hex
  `HasResponse.bitmap`.

In `packs` and `bases`, a string `@label` stands for the `pack_id` saved by
an earlier `upload` step with `save_as: label` (pack IDs are opaque, spec
§5.10.3). Any other string is sent as is.

On an error response, `expect` holds `status` and `error`, the HTTP status
and the protocol error code (spec §4.5; the code is in both the `Error`
body and the `shelter-error-code` header). Codes used here:
`bad_ref_target`, `bad_pack`, `bad_object_id`, `missing_delta_base`,
`bad_object`, `object_id_mismatch`, `bad_pack_id`, `unknown_pack`,
`missing_object`.

Push result outcomes are `UPDATED`, `UNCHANGED`, `STALE`, `INVALID` and
`NOT_ATTEMPTED`. The result messages compared here are the ones spec
§5.11.3–§5.11.5 lists (`invalid ref name`, `conflicts with bookmark a`, …),
and the response `message` is `""`, `everything up to date` or
`push rejected; no refs were updated`. `op_seq` is compared only for
accepted pushes, where it is exact (operation 0 is the project's
creation).

Uploads are validated completely: every frame is decoded, hashed and
structure-checked, including frames for objects the server already has and
repeated frames.

Not covered: limits that need very large bodies (`413 too_large`),
`409 concurrent_push`, fetch responses, and the stored-pack format.
