# Shelter protocol v1: implementer's specification

This document specifies the Shelter sync protocol as the reference
implementation in this repository behaves: the server `shelter-server`
(`src/`) and the CLI `shl` (`crates/shelter-cli`). It is self-contained. A
server or client built from it interoperates with both.

Language-neutral test vectors live in [`conformance/`](../../conformance/).
An implementation that passes them agrees with the reference on every byte
format, validation rule and push outcome they cover.

## 0. Reading guide

### 0.1 Requirement levels

* **MUST / MUST NOT / SHOULD / MAY** follow RFC 2119.
* Sections marked *(reference behavior)* describe what the reference
  implementation does where the protocol leaves room. A reimplementation MAY
  differ there without breaking interoperability.
* Sections marked *(interop)* describe behavior a peer relies on. Changing it
  breaks the other side.

### 0.2 Roles

| Role | Duties |
| --- | --- |
| Server | Hosts projects, validates uploads, keeps the closure invariant, evaluates pushes atomically, answers fetches. |
| Client | Keeps a jj repository with the Git backend, sends pushes, applies fetched views. |

### 0.3 Notation

* `‖` is byte concatenation.
* `hex(x)` is lower-case hexadecimal.
* `varint(n)` is an unsigned LEB128 integer (§1.1).
* `u8`, `u16`, `u64le` are fixed-width unsigned integers. `le` means
  little-endian.
* Message and field names refer to the protobuf schema in §4.3.

### 0.4 Map of the protocol

```mermaid
sequenceDiagram
    participant C as Client
    participant S as Server
    Note over C,S: Discovery
    C->>S: GET {root}/api/shelter/v1/info
    S-->>C: ServerInfo
    C->>S: GET /api/shelter/v1/projects/{path}
    S-->>C: ProjectInfo
    Note over C,S: Fetch (one round trip)
    C->>S: POST …/fetch FetchRequest{haves}
    S-->>C: varint(len) FetchResponseHeader ‖ pack (streamed)
    Note over C,S: Small push (two round trips)
    C->>S: POST …/has HasRequest
    S-->>C: HasResponse bitmap
    C->>S: POST …/push PushRequest{pack, updates}
    S-->>C: PushResponse
    Note over C,S: Large push
    C->>S: GET …/view (lease pre-check)
    C->>S: POST …/packs?base=… (one or more)
    S-->>C: PackUploadResponse{pack_id}
    C->>S: POST …/push PushRequest{packs, updates}
    S-->>C: PushResponse
    Note over C,S: Project management
    C->>S: PATCH /api/shelter/v1/projects/{path} UpdateProjectRequest
    S-->>C: ProjectInfo (possibly at a new path)
    C->>S: DELETE /api/shelter/v1/projects/{path}?project_id=…
    S-->>C: 202 ProjectDeletion (the project goes when it is due)
    C->>S: DELETE …/deletion?project_id=… (cancels it)
    S-->>C: 204 No Content
```

---

## 1. Primitive encodings

### 1.1 Varint

A varint is an unsigned 64-bit integer in LEB128, the encoding protobuf uses
for `uint64`.

* Each byte carries 7 bits, least significant group first.
* The high bit (`0x80`) is set on every byte except the last.
* An encoding is at most 10 bytes. In the tenth byte the 7-bit group MUST be
  `0` or `1`, otherwise the value overflows 64 bits.
* Encodings MUST be minimal. A final byte of `0x00` after at least one
  continuation byte is rejected, so `80 00` is invalid and `00` is the only
  encoding of zero.

Decoders distinguish two failures *(reference behavior)*:

| Input | Result |
| --- | --- |
| Fewer than 10 bytes, all with the high bit set | truncated (wait for more data when streaming) |
| Non-minimal, overflowing, or 10 continuation bytes | malformed |

Examples:

| Value | Bytes |
| --- | --- |
| 0 | `00` |
| 127 | `7f` |
| 128 | `80 01` |
| 300 | `ac 02` |
| 2^64−1 | `ff ff ff ff ff ff ff ff ff 01` |

### 1.2 Hex

* Object IDs in URLs, `tree`/`parent` commit headers and messages are lower
  case.
* Pack IDs and clone hashes are exactly 64 lower-case hex characters.
* Some decoders also accept upper case. §2.6 and §5.9 list where.

### 1.3 Hashes used

| Hash | Use |
| --- | --- |
| SHA-1 | Git object IDs (§2.3) |
| BLAKE3 (32-byte output) | Pack checksum (§3.5), clone cache key (§5.7) |
| SHA-256 | Clone snapshot hash (§5.6.4), reference server's pack IDs (§5.10.4) |

---

## 2. Data model

### 2.1 Object kinds

| Kind | Code | URL name | Git object type | Payload |
| --- | --- | --- | --- | --- |
| commit | `1` | `commit` | `commit` | raw Git commit body |
| tree | `2` | `tree` | `tree` | raw Git tree body |
| file | `3` | `file` | `blob` | file content |
| symlink | `4` | `symlink` | `blob` | symlink target |

Code `0` is reserved as the pack end marker. Codes appear in pack frames and
in the reference server's index. URL names appear in
`GET …/objects/{kind}/{id}`.

A file and a symlink with the same bytes have the same ID, because both are
Git blobs. They are still different objects. Every set or lookup of objects
MUST key on `(kind, id)`, never on `id` alone.

The payload of an object is the Git object body, meaning the bytes Git hashes
after its `"<type> <len>\0"` header. Peers copy payloads into and out of
their Git object databases unchanged.

### 2.2 Object format

Each project has an object format, given at creation (§5.4.1):

```proto
message ObjectFormat {
  string name = 1;               // jj backend name
  uint32 object_id_length = 2;   // bytes
  uint32 change_id_length = 3;   // bytes
  bytes root_commit_id = 4;
  bytes root_change_id = 5;
  bytes empty_tree_id = 6;
}
```

Version 1 defines one format, `git`, which matches jj's Git backend:

| Field | Value |
| --- | --- |
| `name` | `"git"` |
| `object_id_length` | `20` |
| `change_id_length` | `16` |
| `root_commit_id` | 20 zero bytes |
| `root_change_id` | 16 zero bytes |
| `empty_tree_id` | `4b825dc642cb6eb9a060e54bf8d69288fbee4904` |

* Clients MUST compare all six fields with their local repository before
  every clone, fetch and push, and stop on any difference *(interop)*.
* SHA-256 Git repositories are not supported. An object ID length other than
  20 is rejected everywhere.

### 2.3 Object IDs

```text
id = SHA-1( git_type(kind) ‖ " " ‖ decimal(len(payload)) ‖ 0x00 ‖ payload )
```

Example: the symlink target `README.md` (9 bytes) has ID
`42061c01a1c70097d1e4579f29a5adf40abdec95`, the hash of
`"blob 9\0README.md"`.

Every receiver MUST hash every payload it accepts, commits included, and
reject content whose hash differs from the frame's ID.

### 2.4 Implicit objects

Every project, like every jj repository, contains the format's root commit
and empty tree.

* They are never sent in packs.
* Receivers MUST treat them as present.
* The root commit has no parents, root tree `[empty_tree_id]` and change ID
  `root_change_id`.
* The reference client writes the empty tree (payload `""`) into its Git
  object database before it writes the first fetched commit, as jj-lib does.

### 2.5 Trees

#### 2.5.1 Entry encoding

A tree payload is a concatenation of entries with no separator:

```text
entry = mode ‖ " " ‖ name ‖ 0x00 ‖ id        id is object_id_length raw bytes
```

An empty payload is the empty tree.

#### 2.5.2 Modes

| Mode bytes | Entry value |
| --- | --- |
| `100644`, `100664` | file, not executable |
| `100755` | file, executable |
| `120000` | symlink (the ID is a blob holding the target) |
| `40000`, `040000` | tree |
| `160000` | submodule (a commit ID; never transferred) |

Any other mode makes the tree malformed.

#### 2.5.3 Validation

A decoder parses entries left to right and MUST reject the tree when:

| Condition | Reference message |
| --- | --- |
| no space after the mode | `truncated tree entry mode` |
| no NUL after the name | `truncated tree entry name` |
| fewer than `object_id_length` bytes left for the ID | `truncated tree entry id` |
| name is not valid UTF-8 | `tree entry name … is not valid UTF-8` |
| name is empty, `.`, `..`, or contains `/` | `invalid tree entry name …` |
| mode not in §2.5.2 | `tree entry … has unsupported mode …` |
| entry does not sort strictly after the previous one (§2.5.4) | `tree entries are not sorted at …` |
| name repeats an earlier name | `duplicate tree entry …` |

#### 2.5.4 Git order

Git compares names byte-wise, and compares a tree entry's name as if it ended
in `/`:

```text
git_name_cmp(a, a_is_tree, b, b_is_tree):
    n = min(len(a), len(b))
    if a[0:n] != b[0:n]: return bytewise_cmp(a[0:n], b[0:n])
    ca = a[n] if len(a) > n else ('/' if a_is_tree else END)
    cb = b[n] if len(b) > n else ('/' if b_is_tree else END)
    return cmp(ca, cb)                    END sorts before every byte
```

Each entry MUST compare strictly less than the next. So `a.txt` (file) sorts
before `a` (tree, compared as `a/`), and a file `a` sorts before both.

#### 2.5.5 Lookup by name

A lookup MUST NOT assume plain byte order. The reference planner performs two
binary searches, first treating the target as a non-tree, then as a tree, and
takes the first hit. A name containing `/` never matches.

### 2.6 Commits

#### 2.6.1 Layout

```text
tree <hex>
parent <hex>                              zero or more
author <name> <<email>> <seconds> <±hhmm>
committer <name> <<email>> <seconds> <±hhmm>
<other headers>                           any order, any number
                                          empty line
<message>
```

#### 2.6.2 Splitting headers from the message

Lines end with LF (`0x0A`) only. A CR is ordinary data.

```text
pos = 0
loop:
    if pos == len(payload): error "no empty line after the commit headers"
    if payload[pos] == LF: message = payload[pos+1:]; stop  (empty line)
    line = payload[pos : next LF]          no LF → error "truncated commit header"
    name = line up to its first space      no space, or space at index 0 → error
    first = line after that space
    pos = after the LF
    if payload[pos] != ' ': header(name, first, single-line)
    else:
        value = first ‖ LF
        while payload[pos] == ' ':
            value ‖= continuation line without its leading space, including its LF
                                           (no LF → "truncated commit header")
        header(name, value, multi-line)
```

A multi-line value keeps every line terminator after the first line. A
single-line value has none.

#### 2.6.3 Required headers

The first headers MUST be, in this exact order and each single-line:

1. `tree`: exactly `2 × object_id_length` lower-case hex digits;
2. zero or more `parent`: the same format;
3. `author`;
4. `committer`.

Upper-case hex in `tree` or `parent` makes the commit malformed, and so does a
`parent` that is the root commit: only a commit without `parent` headers has
the root commit as its parent, and Git can't read another. A missing
or misplaced required header yields `expected "X" header, found "Y"` or
`missing "X" header`. All remaining headers are *extra headers*. The first of them
MUST be single-line if it is `encoding`. When a name
repeats among the extra headers, the first occurrence wins.

#### 2.6.4 Signatures

An `author` or `committer` value is decoded as follows:

1. `right` = index of the **last** `>`. None is an error.
2. `left` = index of the **first** `<`. None is an error.
3. The name is the bytes before `left`, without the Unicode white space around
   them.
4. The email is the bytes between the run of `<` starting at `left` and the
   run of `>` ending at `right`, without the white space around them. An
   inverted range is an error (`empty identity`).
5. The bytes after `right`, without one leading space, are the time text. One
   that isn't `+ - 0-9 space tab` is an error.
6. Parse the time text (step 7). If it fails, use seconds `0` and offset `0`.
7. Time parsing, which matches gitoxide:
   * Split on whitespace. The first token is the seconds. If it doesn't
     parse as `i64`, use its leading ASCII digits. If there are none, fail.
   * If there is exactly one more token, it is the offset. Otherwise the
     offset is 0.
   * An offset is `±hhmm` (5 chars) or `±hhmmss` (7 chars). The sign is `+`
     or `-`, and the second char must be a digit. A malformed offset is 0.
     There is no range check.
8. `timestamp_millis = seconds × 1000`. Overflow is an error.
9. `tz_offset_minutes = floor(offset_seconds / 60)` (Euclidean division).
10. A name or email that is exactly `JJ_EMPTY_STRING` becomes empty. Other
    bytes are decoded as lossy UTF-8.

#### 2.6.5 Derived jj metadata

Receivers derive each commit's jj view as jj-lib's Git backend does
(`commit_from_git_without_root_parent`):

| Field | Derivation |
| --- | --- |
| `parents` | The `parent` headers in order. None means `[root_commit_id]`. |
| `root_tree` | From `jj:trees` if present (below), else `[tree]`. |
| `extra_trees` | `[tree]` if `jj:trees` is present and `tree` is not among its terms, else empty. This is jj's synthesized `.jjconflict-*` tree. |
| `conflict_labels` | From `jj:conflict-labels` (below), else empty. |
| `change_id` | From `change-id` (below), else the synthetic change ID. |
| `description` | The message as lossy UTF-8. |
| `author`, `committer` | §2.6.4 |
| `signed` | True if an extra header is named exactly `gpgsig` or `gpgsig-sha256`. |

**`jj:trees`.** Split the value on single spaces. Every term MUST decode as
hex (either case) to exactly `object_id_length` bytes. The term count MUST be
odd and at least 3. Terms alternate add, remove, add, and so on. A failure
makes the commit malformed (`invalid jj:trees header`, `jj:trees header has N
terms`).

**`jj:conflict-labels`.** The value MUST be valid UTF-8. Split it on LF
without a trailing empty element. The label count MUST be odd. If there is
more than one label and any label is non-empty, the count MUST equal the
number of `root_tree` terms.

**`change-id`.** jj writes change IDs in *reverse hex*, where `z`…`k` stand
for 0…15 (upper case `Z`…`K` is also accepted). Two characters make one
byte, high nibble first. If the value has odd length, has an invalid digit,
or decodes to a length other than `change_id_length`, it is ignored and the
synthetic change ID applies. This case is not an error.

**Synthetic change ID.**

```text
synthetic(commit_id) = reverse(commit_id[len − change_id_length :]) with each byte bit-reversed
```

Example: commit `0123456789abcdef0123456789abcdef01234567` has synthetic
change ID `e6a2c480f7b3d591e6a2c480f7b3d591`. The reverse-hex string
`zyxwvutsrqponmlkzyxwvutsrqponmlk` decodes to
`0123456789abcdef0123456789abcdef`.

Unknown extra headers, `mergetag`, `encoding` and the like are ignored. They
survive transfer because payloads are raw.

#### 2.6.6 Sender reproducibility *(interop)*

jj can store metadata in a side table next to the Git store, so a commit's jj
view can differ from what its raw bytes say. A sender MUST NOT send a commit
whose local jj parents, root-tree terms, conflict labels or change ID differ
from §2.6.5's derivation. Receivers would see a different commit. The cases
this catches are:

* commits written with `git.write-change-id-header = false`;
* conflicted commits written by jj before 2024, whose tree terms live only in
  the side table;
* commits whose parents are cut off by a shallow Git history.

#### 2.6.7 Decoder strictness *(interop)*

Sections 2.5–2.7 define exactly which objects are valid. The rules were
derived from jj-lib 0.44's Git backend, which parses with gitoxide. That is
why the decoder tolerates upper-case hex in `jj:trees`, `±hhmmss` offsets
and times without digits. The rules are:

* A receiver MUST accept every object §2.5–§2.7 accept, up to the sizes of
  §3.9. A server that is
  stricter would refuse commits jj writes, and a client that is stricter
  would fail fetches the server accepted.
* A server MUST reject every object §2.5–§2.7 reject, because clients rely
  on the server to keep undecodable objects out of projects.
* Later API versions MAY widen the accepted set to follow jj. They MUST NOT
  narrow it, because projects already hold such objects. The exception is an
  object that neither jj nor Git can read: nobody can fetch a project with one.

### 2.7 Symlinks and files

* A symlink payload MUST be valid UTF-8. The server rejects others as
  `bad_object`. The reference client does not check.
* A file payload is arbitrary bytes.

### 2.8 The closure invariant *(interop)*

> A peer that has a commit also has every ancestor of it and every object
> reachable from those commits' root-tree terms and extra trees.

Submodule commits are excluded, because they are never transferred.

The server MUST maintain this invariant on every push (§5.11.6). Both sides
rely on it in three ways:

* a single commit ID stands for its entire closure in `haves` and `has`;
* `has` answers for the whole closure with one bit;
* a delta base taken from a parent commit's trees is always available to the
  receiver.

### 2.9 Project paths

A project path is `owner/name`, or `owner/name+slug` for a **subproject** of
the project `owner/name`, such as the wiki `alice/tools+wiki`.

* Exactly 2 segments, separated by a single `/`. No leading or trailing `/`.
* A segment, without the `+slug` of a subproject, is 1 to 100 bytes from
  `[A-Za-z0-9._-]`.
* A segment does not start with `.` and does not end with `.git`.
* At most one `+`, in the second segment. The slug after it is 1 to 32 bytes
  from `[a-z0-9-]` and starts with a letter.

A valid slug need not name a kind of subproject that the server knows; `wiki`
is the only kind so far. Requests can't create a subproject (§5.4), move one by
itself, or move a project to a subproject path (§5.13).

A subproject always has its parent. It moves with the parent (§5.13) and is
deleted with it (§5.14). Listings leave subprojects out (§5.2), and `GET …` of
the parent names them (§5.3). Its owner, its
collaborators and its settings for pushes to the default bookmark (§5.11.6b)
are those of the parent; wherever this document names them, the parent's are
meant.

In a URL, the `+` may be written `+` or `%2B`. A receiver percent-decodes each
path segment exactly once, and never reads `+` as a space.

### 2.10 Ref names

Bookmark and tag names follow `git check-ref-format --branch` plus extra
rules. A valid name:

* is 1 to 255 bytes long;
* is not `@` and not `HEAD`;
* does not start with `-` and does not end with `.`;
* contains neither `..` nor `@{`;
* contains no control characters, no Unicode whitespace, and none of
  `~ ^ : ? * [ \`;
* splits on `/` into components that are all non-empty, none starting with
  `.`, none ending with `.lock`, and none longer than 250 bytes: Git keeps the
  lock of a ref in `<component>.lock`, and file names have at most 255 bytes.

Valid examples are `main`, `feature/x`, `v1.2.3`, `user@host`, `a@b{c}`,
`naïve`, `@a` and `a/HEAD`. Invalid examples are `a.lock`, `a/.b`, `a..b`,
`a.`, `-rf`, `a b` and `a~1`.

**Proposal refs.** A third namespace holds the refs of anonymous proposals
(pull requests without a bookmark): `pr-N`, where `N` is the proposal's
number, so every proposal ref name matches `^pr-[1-9][0-9]*$` (and is a valid
ref name). Such names are **reserved** for bookmarks, and so is every name
whose first `/`-component is one (`pr-42/x`): a push that creates a bookmark
with one is rejected (§5.11.3), because a client mirrors bookmarks and
proposals into the same remote-tracking ref namespace, where bookmark `pr-42`
and proposal `pr-42` would be the same Git ref, and bookmark `pr-42/x` could
not coexist with proposal `pr-42`. Existing bookmarks with such names can still
be moved and deleted, and clients skip them. A project's default bookmark
can't have a reserved name either. Proposal refs are created and deleted only
by the server (when a proposal is opened, closed, reopened or merged); a push
can only move an existing one, and never with `force` (§5.11.3). They are
fetched only by name (§5.6) and never advertised over Git HTTP. A server that
hosts proposals advertises the `proposals` capability (§4.9).

**Prefix conflicts.** Bookmarks, tags and proposal refs are separate
namespaces. Within one namespace, no name may be a `/`-component prefix of
another, so bookmark `a` and bookmark `a/b` cannot coexist. This lets each
name exist as a Git ref file. The server enforces the rule on the view a push
would produce (§5.11.4). Across bookmarks and proposals, the reserved names
above prevent the same conflict.

**Commit IDs.** A push can't create a bookmark or tag whose name is 40 hex digits, in upper or
lower case: jj and Git clients would read the name as a commit, or the commit's ID as the ref
(§5.11.3). Existing refs with such names can still be moved and deleted. A project's default
bookmark can't have such a name either.

### 2.11 Ref targets

`RefTarget` encodes jj's `Merge<Option<CommitId>>`.

```proto
message RefTarget { repeated bytes terms = 1; }
```

* Terms alternate add, remove, add. An empty term means "absent" inside a
  conflict.
* An **absent ref** is encoded only by leaving the `RefTarget` field unset.
* A present target MUST satisfy these rules, checked in this order:

| Check | Reference message |
| --- | --- |
| at least one term | `ref target has no terms` |
| odd term count | `ref target has N terms` |
| not every term empty (so `[""]` is invalid) | `absent ref target must be encoded as an unset field` |
| every non-empty term is `object_id_length` bytes | `ref target term has N bytes, expected L` |

* A **resolved** target has exactly one non-empty term.
* The *added IDs* of a target are its non-empty terms at even indices.
* Two targets are equal iff both are unset, or both are set with identical
  term lists.
* Servers only accept resolved targets in pushes. A server view therefore
  holds only resolved targets. Clients MUST treat anything else in a fetched
  bookmark as a protocol error.

---

## 3. Pack format

A pack is a streamable container of objects. It is used for upload bodies
(`POST …/packs`), inline pushes (`PushRequest.pack`), fetch responses
(after the header) and the reference server's storage.

### 3.1 Grammar

```text
pack     = header frame* end trailer
header   = "SHPK" version:u8 flags:u8 reserved:u16       8 bytes
frame    = kind:u8 encoding:u8
           varint(id_len) id
           [ varint(base_len) base_id ]                  only if encoding = 2
           varint(size)                                  decoded payload length
           varint(data_len) data
end      = 0x00 varint(object_count)
trailer  = BLAKE3(header ‖ frame* ‖ end)                 32 bytes
```

### 3.2 Header

| Offset | Size | Value | Reader rule |
| --- | --- | --- | --- |
| 0 | 4 | `53 48 50 4B` (`SHPK`) | Reject otherwise (bad magic). |
| 4 | 1 | `0x01` | Reject other versions. |
| 5 | 1 | flags, `0x00` | Reject any non-zero value. No flags exist in v1. |
| 6 | 2 | reserved | Writers write zero. Readers ignore. |

### 3.3 Frames

| Field | Rule |
| --- | --- |
| `kind` | `1`–`4` (§2.1). `0` starts the end record. Other values are malformed. |
| `encoding` | `0` raw, `1` zstd, `2` zstd-delta. Other values are malformed. |
| `id` | Non-empty. Its length MUST equal `object_id_length`; receivers that know the format check it (the server answers `bad_object_id`). |
| `base_id` | Present iff `encoding = 2`. Non-empty, different from `id`, and `object_id_length` bytes. |
| `size` | The decoded payload length. Receivers MUST check it against their object size limit before allocating. |
| `data` | For raw, `data_len` MUST equal `size`. |

The reference parser checks fields in this order: kind, encoding, id
(non-empty), base (non-empty, ≠ id), size, data, raw size equality.

### 3.4 Encodings

**Raw (`0`).** `data` is the payload.

**zstd (`1`).** `data` is a zstd frame (RFC 8878) whose content is the
payload. The rules are:

* `data` MUST be exactly one zstd frame. Readers MUST reject trailing bytes
  and further frames, skippable frames included.
* The window that the frame's header asks for MUST NOT exceed 2^27 bytes. Readers
  MUST check the header, also of a frame that declares its content size, and
  also when that makes the content the window (single segment): zstd ignores
  its own limit in calls that decompress such a frame at once.
* The decompressed length MUST equal `size`. Readers decompress into a
  buffer of at most `size` bytes and fail on any difference.

**zstd-delta (`2`).** `data` is one zstd frame compressed with the payload of
`base_id` as a **raw-content prefix**. That means `ZSTD_CCtx_refPrefix` to
compress and `ZSTD_DCtx_refPrefix` to decompress, the mechanism behind
`zstd --patch-from`. The zstd rules above apply, and so do these:

* The base is the object `(kind, base_id)`, with the **same kind** as the
  frame. Receivers look it up by kind and ID, so a base of another kind is
  "missing".
* The receiver MUST have the base payload before it decodes the frame. The
  base is an earlier frame of the same pack, an object the receiver already
  has, or, for uploads only, an object of a pack named in `?base=` (§5.10).
  A base that appears *later* in the same pack is missing.
* Receivers MUST support window log 27 for both encodings. The reference
  decoder sets `ZSTD_d_windowLogMax = 27`.
* The prefix MUST be passed as raw content, never as a trained dictionary,
  so a base that starts with the zstd dictionary magic is not misread.
* Writers SHOULD set the zstd content-checksum flag. The reference writer
  always does, so decoding against the wrong base fails loudly.

### 3.5 End record and trailer

* The end record is `0x00 ‖ varint(object_count)`, where `object_count` is
  the number of frames in the pack.
* Readers MUST reject a count that differs from the frames read.
* Readers MUST reject bytes between the end record and the trailer.
* The trailer is the 32-byte BLAKE3 hash of everything before it. Readers
  MUST verify it. Streaming readers hash incrementally.
* Readers MUST reject bytes after the trailer.

The smallest pack is 42 bytes, with no frames:

```text
53 48 50 4b 01 00 00 00                             header
00 00                                               end, object_count = 0
88 87 d8 66 46 d5 94 0a e6 e8 89 f9 c3 48 a9 65     trailer
6c c0 06 45 f0 e6 8d ea 21 98 d2 a9 be 08 0a 3a
```

A pack with one valid symlink, target `README.md`, raw:

```text
53 48 50 4b 01 00 00 00                             header
04 00                                               kind = symlink, encoding = raw
14 42 06 1c 01 a1 c7 00 97 d1 e4 57 9f 29 a5 ad     id_len = 20, id
   f4 0a bd ec 95
09                                                  size = 9
09 52 45 41 44 4d 45 2e 6d 64                       data_len = 9, "README.md"
00 01                                               end, object_count = 1
ed 3e 53 54 a5 9b 5c 90 00 f4 56 76 13 09 15 42     trailer
a7 ff 0b 66 1c f3 9c 96 9f 59 48 10 49 f1 b0 ce
```

### 3.6 Ordering *(interop)*

Frames MUST be in dependency order. For every frame F:

* F's delta base, if it is in the same pack, comes before F;
* every object F references that is in the same pack comes before F. That
  covers tree entries, root-tree terms, extra trees and parents.

The planner (§6.1) produces this order, which is files and symlinks, then
their tree (post-order), then the commit, with commits parents first.
Splitting a plan at commit boundaries keeps the order across packs.

Receivers MUST tolerate redundant frames. That covers objects they already
have and the same object twice.

The reference server checks the order only for delta bases. A push of packs with
another order is still complete (§5.11.6), and what the server sends is ordered
by its own plan.

### 3.7 Streaming decoder *(reference behavior)*

The reference `PackDecoder` is a state machine:

```mermaid
stateDiagram-v2
    [*] --> Header
    Header --> Frames: 8 bytes, valid header
    Frames --> Frames: complete frame → yield it
    Frames --> Trailer: end record, count matches
    Trailer --> Finished: 32 bytes equal the running BLAKE3
    Finished --> [*]
```

* `push(bytes)` appends received data.
* `next_frame()` returns the next complete frame, or nothing when it needs
  more data. A partial magic that already mismatches fails at once.
* `finish()` fails with "truncated" unless the state is `Finished` and no
  bytes follow the trailer.

### 3.8 Encoder choice *(reference behavior)*

Receivers MUST accept any valid encoding for any object. The reference
encoder chooses as follows (zstd level 3):

```text
encode(payload, base):
    if len(payload) < 64: return raw
    if base given and len(base) > 0 and len(base) + len(payload) ≤ 2^27:
        delta = zstd_delta(payload, base,
                           windowLog = clamp(ceil(log2(len(base)+len(payload))), 10, 27),
                           checksum = on)
        if len(delta) < len(payload):
            if len(payload) > 4096: return delta
            cost = len(delta) + len(varint(len(base_id))) + len(base_id)
    plain = zstd(payload, level 3)
    if cost was set and cost < min(len(plain), len(payload)): return delta
    if len(plain) < len(payload): return plain
    return raw
```

### 3.9 Limits

| Limit | Server | Reference client |
| --- | --- | --- |
| Upload pack body | `max_pack_size`, default 1 GiB | n/a |
| Inline push pack | `max_inline_pack_size`, default 8 MiB | n/a |
| Frames of an uploaded pack | `max_pack_objects`, default 1,000,000 | n/a |
| `size` of all frames of an uploaded pack together | `max_pack_decoded_size`, default 16 GiB | n/a |
| Commits of an uploaded pack together | 256 MiB, where each new one counts 512 bytes more | n/a |
| Memory for the commits and object list of an uploaded pack, with those of its base packs | the limit of §5.11.2 | n/a |
| Decoded file `size` | 512 MiB | 1 GiB |
| Decoded commit `size` | 4 MiB | 1 GiB |
| Decoded tree `size` | 32 MiB | 1 GiB |
| Decoded symlink `size` | 1 MiB | 1 GiB |
| `size` of a zstd-delta frame and its base together | 2^27 bytes | n/a |
| `data_len` of a frame, except a full frame of a file | `size` + 8 MiB | n/a |
| Zstd window | 2^27 | 2^27 |
| Fetch response header | n/a | 256 MiB |
| Folders nested in each other | 512, for what a push adds | 512, for what a push adds |
| Path of a file, folder, symlink or submodule | 4,096 bytes, for what a push adds | the same |
| Parents of a commit | 1,000, for what a push adds | the same |
| Sides of a conflicted commit | 1,000, for what a push adds | the same |

A frame whose `size` exceeds the limit of its kind is rejected before any
allocation. The server reports that, a delta whose base is too large, and a frame
whose data is too long as `400 bad_pack`.

The limits of a whole pack answer `413 too_large`; a client splits the pack.
Without them, a few bytes could keep a server busy for hours: 16 KiB of zstd data
decode to 512 MiB, and a delta of 100 bytes to a tree of a megabyte. A client
with many versions of large folders therefore has to split its packs by
`max_pack_decoded_size` long before they reach `max_pack_size`. A server MAY also
answer `413 too_large` when delta bases that are not in its memory make it decode
more than four times `max_pack_decoded_size`.

The last four are not limits of the format: a client MUST accept deeper trees,
longer paths, and commits with more parents or sides in a fetch. §6.1.5 and
§6.1.6 have the rules and the reasons.

### 3.10 Abort record

A fetch response can fail after the server has started streaming. If the
client listed the `abort-record` capability (§5.1), the server ends the pack
with an abort record in place of the end record:

```text
abort = 0xFF ‖ varint(len) ‖ Error            Error is the protobuf message of §4.3
```

* Nothing follows an abort record. There is no trailer.
* `len` MUST NOT exceed 1 MiB.
* The reader MUST report the carried `code` and `message` and MUST treat the
  fetch as failed. Retrying the same request is pointless unless the code is
  `internal` and the operator fixed the cause.
* Kind `0xFF` is only valid in fetch responses to clients that listed the
  capability. Everywhere else, including uploads and clone snapshots,
  readers MUST reject it as an unknown kind.
* Frames before the abort record are complete and valid. A client MAY keep
  them, because each commit frame completes its closure (§3.6).

---

## 4. Transport

### 4.1 HTTP

* HTTP/1.1 or HTTP/2, with or without TLS.
* All protocol paths start with `/api/shelter/v1`. The version lives only in
  the path.
* The rest of `/api/` is outside the protocol. A server MAY serve other APIs
  there, e.g. a JSON REST API at `/api/v1`.
* Project endpoints are `/api/shelter/v1/projects/{owner}/{name}` and
  `/api/shelter/v1/projects/{owner}/{name}/{endpoint}`. A server MAY live under a
  path prefix, `https://host/prefix/api/shelter/v1/…`.
* Breaking change: earlier versions of this document placed the protocol at
  `/api/v1`. Clients and servers from before the move do not interoperate
  with ones after it.
* The user-facing project URL is `{server_root}/{path}`.

### 4.2 Content types

| Content type | Body |
| --- | --- |
| `application/x-protobuf` | One protobuf message (requests, responses, errors) |
| `application/x-shelter-pack` | A bare pack (upload body) |
| `application/x-shelter-fetch` | `varint(len) ‖ FetchResponseHeader ‖ pack` |
| `application/octet-stream` | One object payload |

Clients SHOULD send the matching `Content-Type`. The reference server does
not check request content types. It decodes each body by endpoint.

### 4.3 Message schema (normative)

Package `shelter.v1`, proto3. Field numbers are part of the wire format.
Receivers MUST ignore unknown fields. New fields get new numbers.

```proto
syntax = "proto3";
package shelter.v1;

message ServerInfo {
  string server_version = 1;
  repeated uint32 api_versions = 2;
  repeated string capabilities = 3;
  uint64 max_pack_size = 4;
  uint64 max_inline_pack_size = 5;
  repeated string object_formats = 6;
  uint64 max_pack_decoded_size = 7; // §3.9
  uint64 max_pack_objects = 8;
}

message ObjectFormat {
  string name = 1;
  uint32 object_id_length = 2;
  uint32 change_id_length = 3;
  bytes root_commit_id = 4;
  bytes root_change_id = 5;
  bytes empty_tree_id = 6;
}

message Error {
  string code = 1;
  string message = 2;
}

message CreateProjectRequest {
  ObjectFormat object_format = 1;
  string default_bookmark = 2;      // "" means "main"
  string description = 3;
}

message UpdateProjectRequest {     // PATCH body (§5.13)
  bytes project_id = 1;             // guard; empty = no guard
  optional string path = 2;         // move to this path on the same server
  optional string default_bookmark = 3;   // "" means "main"
  optional string description = 4;  // "" clears it
}

message ProjectDeletion {          // response of §5.14
  int64 delete_at_millis = 1;       // when the project is deleted
}

message ProjectInfo {
  string path = 1;
  bytes project_id = 2;             // 16 random bytes
  ObjectFormat object_format = 3;
  string default_bookmark = 4;
  string description = 5;
  int64 created_at_millis = 6;
  uint64 op_seq = 7;
  repeated string subprojects = 8;  // paths; only in the response of §5.3
  repeated Restore restores = 9;    // oldest first; only in the response of §5.3
}

message Restore {                  // the server went back to a backup (§5.5.1)
  bytes id = 1;                     // random; another one for each restore
  uint64 op_seq = 2;                // the last operation of the project in the backup
}

message ProjectList {
  repeated ProjectInfo projects = 1;
  string next_after = 2;
}

message RefTarget { repeated bytes terms = 1; }

message Ref {
  string name = 1;
  RefTarget target = 2;
}

enum RefKind {                     // field 2 was `bool is_tag` (wire-compatible)
  BOOKMARK = 0;
  TAG = 1;
  PROPOSAL = 2;
}

message View {
  uint64 op_seq = 1;
  repeated Ref bookmarks = 2;       // sorted by name
  repeated Ref tags = 3;            // sorted by name
  repeated Ref proposals = 4;       // sorted by name; only when asked for (§5.5, §5.6)
  repeated Restore restores = 5;    // oldest first
}

message FetchRequest {
  repeated bytes haves = 1;
  repeated string bookmarks = 2;    // exact names; empty = all
  bool skip_tags = 3;
  repeated bytes wants = 4;
  repeated string capabilities = 5;
  repeated string proposals = 6;    // exact names; empty = none
}

message FetchResponseHeader {
  View view = 1;
  bool partial = 2;
}

message HasRequest { repeated bytes commit_ids = 1; }
message HasResponse { bytes bitmap = 1; }

message PackUploadResponse {
  string pack_id = 1;               // "" if nothing new was stored
  uint64 objects_received = 2;
  uint64 objects_stored = 3;
  uint64 commits_stored = 4;
}

message RefUpdate {
  string name = 1;
  RefTarget expected = 2;           // unset = "must not exist"
  RefTarget new_target = 3;         // unset = delete
  bool force = 4;                   // skip the expected check
}

message PushRequest {
  repeated string packs = 1;
  repeated RefUpdate bookmarks = 2;
  repeated RefUpdate tags = 3;
  string description = 4;
  string client = 5;
  bytes pack = 6;                   // optional inline pack
  repeated string capabilities = 7; // optional features the client handles
  repeated RefUpdate proposals = 8; // moves of existing proposal refs
}

message RefUpdateResult {
  enum Outcome {
    UPDATED = 0;
    UNCHANGED = 1;
    STALE = 2;
    INVALID = 3;
    NOT_ATTEMPTED = 4;
  }
  string name = 1;
  RefKind kind = 2;
  Outcome outcome = 3;
  RefTarget actual = 4;             // server target at evaluation; unset = absent
  string message = 5;
}

message PushResponse {
  bool accepted = 1;
  uint64 op_seq = 2;                // new operation, or the one evaluated against
  repeated RefUpdateResult results = 3;
  string message = 4;
  repeated Restore restores = 5;    // oldest first
}

message RefChange {
  string name = 1;
  RefKind kind = 2;
  RefTarget old_target = 3;
  RefTarget new_target = 4;
}

message OperationSummary {
  uint64 seq = 1;
  int64 timestamp_millis = 2;
  string description = 3;
  string client = 4;
  repeated RefChange changes = 5;
  repeated string added_packs = 6;
}

message OperationLog { repeated OperationSummary operations = 1; }
```

Unset message fields (`RefTarget`, `View`, `ObjectFormat`) carry meaning,
and so does the presence of the `optional` fields of
`UpdateProjectRequest`. Implementations MUST use a protobuf library that
distinguishes an unset field from an empty one.

`RefKind` replaced `bool is_tag = 2` in `RefUpdateResult` and `RefChange`.
Both encode as a varint in field 2 with `BOOKMARK = false = 0` and
`TAG = true = 1`, so old and new peers read each other's messages. An old
client would read `PROPOSAL` as a tag, but it only meets one in the
operation log (§5.12), since it never sends proposal updates.

### 4.4 Headers

| Header | Direction | Meaning |
| --- | --- | --- |
| `shelter-error-code` | response | The error code on every error response |
| `ETag`, `If-None-Match` | both | View polling, objects, clone snapshots (§4.8) |
| `Cache-Control` | response | `private, no-cache` on views; `private, max-age=31536000, immutable` on objects and clone snapshots, or `public, max-age=31536000, s-maxage=60, immutable` for a request without credentials, so of a public project (which can stop being public, so a shared cache keeps them for a minute); `private, no-store` on everything else |
| `Location` | response | Relative clone redirect target |
| `Accept-Encoding`, `Content-Encoding`, `Vary` | both | zstd object bodies (§5.9) |
| `Authorization` | request | `Bearer {token}`, or HTTP `Basic` whose password is the token. Only `info` and reads of a public project work without it (§7.2) |
| `User-Agent` | request | Reference client sends `shelter-cli/<version>` |

### 4.5 Errors

Every response under `/api/shelter/` with a status other than 1xx, 2xx, 303
and 304 has `Content-Type: application/x-protobuf`, an
`Error { code, message }` body, and a `shelter-error-code` header carrying
`code`.

| Status | Code | Raised when |
| --- | --- | --- |
| 400 | `bad_message` | The body isn't the expected protobuf message, can't be read, or a query parameter is invalid (`invalid limit "x"`). Also the fallback code for other 4xx responses produced outside the handlers. |
| 400 | `bad_project_path` | The path fails §2.9, or so does `UpdateProjectRequest.path`. Also a create at a subproject path, a move to one, and a move of a subproject. |
| 400 | `bad_project_id` | `UpdateProjectRequest.project_id` is neither empty nor 16 bytes, or the `project_id` query parameter (§5) is not 32 lower-case hex characters. |
| 400 | `bad_description` | The description of a new or updated project has more than 2,048 bytes. |
| 400 | `bad_object_format` | `CreateProjectRequest.object_format` is missing or fails §5.4.1. |
| 400 | `bad_ref_name` | The default bookmark of a new or updated project is invalid, reserved for proposal refs, or looks like a commit ID (§2.10). |
| 400 | `bad_ref_target` | A push's `expected` or `new_target` fails §2.11. |
| 400 | `bad_pack` | Pack framing, magic, version, flags, varint, count, checksum, the size limit of an object (§3.9), or decompression error, including zstd data that isn't exactly one frame. |
| 400 | `bad_object_id` | A frame ID or base ID has the wrong length, or an object URL ID is bad. |
| 400 | `missing_delta_base` | A delta base is not available (§3.4). |
| 400 | `bad_object` | A commit, tree or symlink fails §2.5–§2.7. |
| 400 | `object_id_mismatch` | A payload doesn't hash to its frame ID. |
| 400 | `bad_pack_id` | A pack ID in `PushRequest.packs` or `?base=` is not 64 lower-case hex characters. |
| 400 | `unknown_pack` | The server has no pack with that ID in this project: it was never uploaded, or it was dropped since (§5.10.3). |
| 400 | `missing_object` | The push is not closed (§5.11.6). |
| 400 | `tree_too_deep` | A pushed commit adds a folder nested more than 512 folders deep, or one that has more than 2,000,000 entries together with the folders around it (§5.11.6, §6.1.5). |
| 400 | `path_too_long` | A pushed commit adds a path longer than 4,096 bytes (§5.11.6, §6.1.5). |
| 400 | `too_many_parents` | A pushed commit has more than 1,000 parents (§5.11.2, §6.1.6). |
| 400 | `too_many_sides` | A pushed commit is a conflict of more than 1,000 sides, or has more conflict labels than root trees (§5.10, §5.11.2, §6.1.6). |
| 400 | `too_many_refs` | A push would give the project more than 50,000 bookmarks and tags together (§5.11.2). |
| 400 | `bad_kind` | Unknown kind in the object URL. |
| 400 | `bad_clone_id` | The clone hash is not 64 lower-case hex characters. |
| 401 | `unauthorized` | The request needs credentials and carries none (also a read of a project that is missing or not public), or it carries credentials of another scheme, a wrong, expired or revoked token, or an `Authorization` header that isn't visible ASCII (§7.2). |
| 403 | `forbidden` | The token is valid but its user is refused (banned), or the caller may not make the request: a create under another owner, a `PATCH` or `DELETE` by a non-maintainer, a `PATCH` that changes the default bookmark by a caller who isn't a project admin, a move by a caller who is neither the owner nor a server administrator, or a move under another owner (§7.2, §5.13.1). |
| 403 | `token_paused` | The token is valid, but the server was restored from a backup, and its owner hasn't confirmed it since. The message says where they can. A client keeps the token. |
| 403 | `trunk_push_forbidden` | A push creates, moves or deletes a protected bookmark without the right to (§5.11.6b). |
| 404 | `not_found` | Unknown route or endpoint. |
| 404 | `project_not_found` | The project doesn't exist, was moved away or permanently deleted (§5.13, §5.14), or is still being moved to this path. |
| 404 | `unknown_commit` | `FetchRequest.wants` names a commit the server lacks. |
| 404 | `unknown_operation` | The project has no operation `?op=` (§5.5). |
| 404 | `object_not_found` | The object endpoint lacks the object. |
| 404 | `clone_expired` | The clone snapshot is gone. Repeat the fetch. |
| 405 | `method_not_allowed` | A known endpoint with the wrong method. |
| 409 | `project_exists` | Creation of an existing project, or a move onto one. |
| 409 | `project_id_mismatch` | The project at the path doesn't have the `project_id` that the request names (§5). |
| 409 | `concurrent_push` | The push, or a `PATCH`, lost the race for the next operation 5 times. |
| 409 | `bookmark_pinned` | A push deletes a bookmark that a release pins (§5.11.6b). The message names the bookmark and the releases. |
| 409 | `unsigned_commits` | A push moves a protected bookmark to a landing commit without a verified signature (§5.11.6b). The message names the bookmark and the commits, also any conflicted ones. |
| 409 | `trunk_rule` | A push moves a protected bookmark to conflicted commits, all of them signed if the project requires it (§5.11.6b). The message names the bookmark and the commits. |
| 413 | `too_large` | A body or a list in a request exceeds its limit (§4.6), a pack one of those of whole packs (§3.9), or the packs that a request names, or the project with them, that of the memory for them (§5.11.2). |
| 413 | `upload_quota` | The caller's uploads that no push published have more than 128 GiB together (§5.10.3). |
| 429 | `rate_limited` | Too many authentication attempts; retry after the `Retry-After` header. |
| 408 | `request_timeout` | The body took too long to arrive (§4.6). |
| 503 | `uploads_busy` | The caller already has two requests running that have or name packs (uploads, pushes, new proposals, scratch runs), or 16 fetches that the server plans for one client (all but full clones with a snapshot), or the server has no memory left for another large push, for more than a minute; retry after the `Retry-After` header. |
| 503 | `timeout` | Decoding an upload took more than 45 minutes, or checking the pushed history more than 6 hours; push it in parts. |
| 503 | `packs_checking` | The server still checks the packs that the push names (§5.11.2). Send the same request again. |
| 503 | `projects_busy` | Others in use take all the memory for projects, and this one isn't loaded, or has no room for what the request adds; retry after the `Retry-After` header. |
| 503 | `visitors_busy` | Too many requests without credentials at once; retry after the `Retry-After` header, or send credentials. |
| 500 | `internal` | Storage failure or another server-side fault. |

Clients SHOULD read the code from the body when it decodes, otherwise from
the header. A rejected push is **not** an error. It answers `200` with
`accepted = false`.

### 4.6 Body limits

| Request | Limit |
| --- | --- |
| `POST …/packs` | `max_pack_size` |
| `POST …/push` | `max_inline_pack_size` + 8 MiB, 10,000 ref updates, 4,096 packs, and 200,000 entries in all |
| `?base=` of `POST …/packs` | 4,096, as far as they fit in the 64 KiB of a request line |
| `POST …/fetch`, `POST …/has` | 8 MiB, and 200,000 entries in all |
| Creating a project, and PATCH bodies | 1 MiB |
| `PushRequest.pack` | `max_inline_pack_size` (checked after decoding the request) |

Exceeding a limit answers `413 too_large`, before the body is read if its
`Content-Length` tells. A body that brings nothing for 60 seconds answers
`408 request_timeout`, and so does one without credentials that isn't complete
after 60 seconds. The server MAY change its limits
at any time. Clients learn those of packs from `ServerInfo`.

### 4.7 Routing *(reference behavior, observable)*

| Method | Path | Handler |
| --- | --- | --- |
| GET | `/` | Plain-text banner |
| GET | `/healthz` | `200`, body `ok` |
| GET | `/api/shelter/v1/info` | §5.1 |
| GET | `/api/shelter/v1/projects` | §5.2 |
| GET, POST, PATCH, DELETE | `/api/shelter/v1/projects/{rest…}` | Split `rest` after its **second** segment. The first two segments are the project path, validated by §2.9; fewer than two answer `400 bad_project_path`. The remainder after the following `/` is the endpoint, `""` when absent. A `/` right after the project path with nothing after it (`owner/name/`) answers `400 bad_project_path`. |

Project endpoints:

| Endpoint | GET | POST | PATCH, DELETE |
| --- | --- | --- | --- |
| `""` | §5.3 project info | §5.4 create | §5.13 update, §5.14 delete |
| `view` | §5.5 | 405 | 405 |
| `fetch` | 405 | §5.6 | 405 |
| `clones/{hash}` | §5.7 | 405 | 405 |
| `has` | 405 | §5.8 | 405 |
| `objects/{kind}/{id}` | §5.9 | 405 | 405 |
| `packs` | 405 | §5.10 | 405 |
| `push` | 405 | §5.11 | 405 |
| `ops` | §5.12 | 405 | 405 |
| `deletion` | 405 | 405 | `PATCH` 405, `DELETE` §5.15 |
| anything else | 404 `not_found` | 404 `not_found` | 404 `not_found` |

* A trailing slash after the project path makes the path invalid
  (`400 bad_project_path`).
* The path is checked before the project is loaded, and the project
  before endpoint-specific parameters. A missing project answers
  `404 project_not_found` on every endpoint except creation.
* The POST and PATCH endpoint name is checked before the body is read. So are
  the access to the project and the `project_id` guard for `fetch`, `has`, `packs`
  and `push`, and again once the body has arrived.
* Other methods answer `405 method_not_allowed`.
* Unknown paths under `/api/shelter/` answer `404 not_found`. Other unknown
  paths answer `404` without an `Error` body.

### 4.8 Conditional requests

Every ETag the server sends is strong and quoted. For `If-None-Match` the
server uses the weak comparison of RFC 9110:

* `*` matches.
* Otherwise every comma-separated entry of every `If-None-Match` header is
  tried, after trimming spaces and dropping a `W/` prefix.
* A match answers `304 Not Modified` with the ETag and no body. Objects and
  clone snapshots also repeat their `Cache-Control` header.

Weak comparison matters because proxies that recompress responses mark
ETags weak.

### 4.9 Capabilities

A capability names an optional feature. Features are negotiated per
direction:

* **Response features.** A server MUST NOT use a feature in a response unless
  the request listed it, in `FetchRequest.capabilities` or
  `PushRequest.capabilities`.
* **Request features.** A client MUST NOT use a feature in a request unless
  `ServerInfo.capabilities` lists it.
* Everyone ignores capabilities they don't know.
* zstd and zstd-delta frames are part of the base protocol and never appear
  as capabilities.

| Capability | Direction | Meaning |
| --- | --- | --- |
| `abort-record` | fetch response | The pack may end with an abort record (§3.10). |
| `scheduled-deletion` | delete requests | `DELETE …` schedules the deletion of a project (§5.14), and `DELETE …/deletion` cancels it (§5.15). A server without it deletes the project at once and for good, so a client that promises a delay MUST NOT send `DELETE …` to it. |
| `proposals` | fetch and push requests | The server hosts proposals: views carry `proposals`, and `FetchRequest.proposals` and `PushRequest.proposals` are honored (§2.10). A client MUST NOT send proposal names to a server without it, which would ignore them. |

Push, `has` and uploads define no response capabilities in version 1.

---

## 5. Endpoints

`…` stands for `/api/shelter/v1/projects/{path}`. Reads of a
public project (`GET` except `ops`, fetch, and `has`) work without credentials; every other
request needs an authenticated caller (§7.2), and fails with
`401 unauthorized` before anything but the project path is checked. Wrong
credentials fail the same way on every endpoint.

**Project guard.** Every request to an existing project takes the query parameter
`project_id`, the project's ID as 32 lower-case hex characters; a `PATCH` has it
in its body instead (§5.13). If another project is at the path, for example
because the one that the client knows was moved and its path taken, the request
fails with `409 project_id_mismatch` before it reads or changes anything. Another
value answers `400 bad_project_id`. Without the parameter there is no check.
Clients SHOULD send it for every project whose ID they have recorded.

### 5.1 `GET /api/shelter/v1/info`

Response: `ServerInfo`.

| Field | Reference value |
| --- | --- |
| `server_version` | `shelter-server/0.1.0` |
| `api_versions` | `[1]` |
| `capabilities` | `["abort-record", "proposals", "scheduled-deletion"]` |
| `max_pack_size` | `1073741824` by default |
| `max_inline_pack_size` | `8388608` by default |
| `max_pack_decoded_size` | `17179869184` |
| `max_pack_objects` | `1000000` |
| `object_formats` | `["git"]` |

A server lists in `capabilities` every feature it supports (§4.9).

### 5.2 `GET /api/shelter/v1/projects?prefix=P&after=A&limit=N`

Response: `ProjectList`.

* The listing leaves subprojects (§2.9) out, whatever `prefix` is, and projects that the caller
  may not read. Those answer every other request with `404 project_not_found`, like a project that
  doesn't exist.
* `prefix` keeps projects whose path starts with `P`. Default `""`.
* `after` keeps projects whose path sorts after `A`. Default `""`.
* `limit` defaults to 100 and is clamped to 1–1000. A non-numeric value
  answers `400 bad_message`.
* Paths sort segment by segment, comparing segments byte-wise, so
  `a/z` < `a-b/a`. `prefix` is a plain string prefix of the path.
* `next_after` is the last returned path if more results exist, otherwise
  `""`.
* For projects not loaded in memory, `op_seq`, `default_bookmark` and
  `description` may lag behind the latest operation.
* A listing MAY include a project that is being created, moved or deleted
  (§5.13, §5.14), which `GET …` answers with `404 project_not_found`.

### 5.3 `GET …`

Response: `ProjectInfo` for the latest operation, or `404 project_not_found`.

`subprojects` lists the paths of the project's subprojects (§2.9), sorted. No
other response sets it. A client that deletes the project SHOULD name them
when it asks the user to confirm, because they are deleted too (§5.14). An
older server leaves the field out, so an empty list doesn't prove that there
are none.

`restores` says, with `op_seq`, whether the server lost operations that the
client knows (§5.5.1). No other response with a `ProjectInfo` sets it.

### 5.4 `POST …` (create)

Request: `CreateProjectRequest`. Response: `201 Created` with `ProjectInfo`.

The caller must be the owner named by the path (its first segment equals the
caller's username) or a server administrator, else `403 forbidden`. The
reference server records the caller as the project's owner.

#### 5.4.1 Validation, in order

| Check | Error |
| --- | --- |
| `{path}` is not a subproject path (§2.9) | `400 bad_project_path` |
| `object_format` is set | `400 bad_object_format` `missing object format` |
| `name == "git"` | `bad_object_format` |
| `object_id_length == 20` | `bad_object_format` |
| `change_id_length == 16` | `bad_object_format` |
| `root_commit_id` is 20 zero bytes | `bad_object_format` |
| `root_change_id` is 16 zero bytes | `bad_object_format` |
| `empty_tree_id` is the hash of the empty tree | `bad_object_format` |
| `default_bookmark` (`""` → `main`) is a valid ref name | `400 bad_ref_name` |
| `description` has at most 2,048 bytes | `400 bad_description` |
| the project doesn't exist | `409 project_exists` |

Creation picks 16 random bytes as `project_id` and writes operation 0 with
description `create project`, an empty client and an empty view. Clients
use `project_id` to tell whether a changed URL points at the same project.
A move (§5.13) keeps it; a project created at a freed path gets a new one.

### 5.5 `GET …/view`

Response: `View` of the latest operation, with refs sorted by name. Unlike a
fetch, it includes every proposal ref, so a client can check its leases on
them before a push.

* Response headers are an `ETag` and `Cache-Control: private, no-cache`. The ETag
  is another one after each operation, and after a restore (§5.5.1). So a client
  compares ETags as a whole, and reads no `op_seq` from them.
* A matching `If-None-Match` (§4.8) gets `304 Not Modified`.
* `?op=N` asks for the refs after operation `N`, without `restores` and an `ETag`. It
  needs credentials, like the operation log (§5.12), or else gets `401 unauthorized`,
  and `404 unknown_operation` if there is no such operation. An older server ignores
  the parameter, so a client checks the `op_seq` of the response.

#### 5.5.1 Restores

A server that was restored from a backup lacks the operations that came after it, and
gives their numbers again to new ones. So `op_seq` alone doesn't say which operation a
client has seen. Each answer with an `op_seq` that a client records (§5.3, §5.5, §5.6,
§5.11) also has the `restores` of the server before that operation. A server MUST add
one, with a new `id`, whenever its operations may have gone back.

A client that knows operation `S` after the restores `K` gets an answer with operation
`T` after the restores `N`. Let `i` be the number of restores with equal IDs that both
lists start with. The last operation that both have is then

```text
last = min(S, T, K[i].op_seq if there is one, N[i].op_seq if there is one)
```

If `last < S`, the server lost what came after `last`, and the client may be the last one
that has it. The rules for a client are in §7.5.5. A client that is only behind, or that
saw nothing of what was lost, has `last == S`, and does nothing.

### 5.6 `POST …/fetch`

Request: `FetchRequest`. Response: `200`,
`Content-Type: application/x-shelter-fetch`, or `303 See Other` (§5.6.4).

#### 5.6.1 Request semantics

| Field | Meaning |
| --- | --- |
| `haves` | Commits the client has, with closure. Unknown or malformed IDs are ignored. |
| `bookmarks` | Exact names. Empty means all. Names the server lacks are silently absent from the response. |
| `skip_tags` | Omit tags from the view and from `wants`. |
| `proposals` | Exact proposal ref names (§2.10). Empty means none: proposal refs are only sent when asked for by name. |
| `wants` | Extra commits to send even if no ref points at them. Each MUST exist, else `404 unknown_commit`. The commit of a scratch CI run exists only for the run's owner and the project's maintainers, and without credentials only public commits exist (§7.2). |
| `capabilities` | §4.9. |

#### 5.6.2 Server algorithm

1. Read the latest operation's view.
2. `partial = (bookmarks non-empty)`. The selected bookmarks are the view's
   bookmarks, filtered to the requested names when partial.
3. The selected tags are all tags, or none with `skip_tags`. The selected
   proposal refs are the view's proposal refs whose names are in
   `proposals` (none when it is empty).
4. `wants` = added IDs of every selected ref target, plus
   `FetchRequest.wants`.
5. `haves'` = the `haves` that the server knows.
6. `send` = `missing(wants, haves')` (§6.2), parents first.
7. Predecessor hints. If `send` and `haves'` are both non-empty, take the
   first 10,000 commits of `missing(haves', wants)`, the commits the client
   has outside the wanted history. Index them by change ID.
8. Write `varint(len(header)) ‖ header`, where
   `header = FetchResponseHeader{ view{op_seq, selected bookmarks, selected tags, selected proposals}, partial }`.
   The server sends this before planning anything.
9. Plan commit by commit (§6.1), passing as hints the indexed commits with
   the same change ID. After each commit, choose frames (§6.4) and append
   them to the pack. The reference server flushes every 256 KiB, also in the
   middle of a commit or a frame, and reads at most 4 MiB ahead of the client.
10. Write the end record and trailer.

The response is a consistent snapshot. Its objects match the view at
`view.op_seq`.

If the server fails mid-stream, it MUST NOT send a well-formed trailer. With
the `abort-record` capability it ends the pack with an abort record carrying
the error (§3.10). Without it, it aborts the connection, and the client sees
a truncated pack.

#### 5.6.3 Response body

```text
varint(n) ‖ FetchResponseHeader (n bytes) ‖ pack
```

* `partial = true` means bookmarks missing from the view were not requested.
  They are not deletions.
* `partial` does not apply to proposal refs: `view.proposals` holds exactly
  the requested names that exist, so a requested name missing from it has
  been deleted (its proposal was merged or closed), whatever `partial` is.
* An up-to-date client receives the header and a 42-byte empty pack.
* The header carries no counts. The end record does.

#### 5.6.4 Clone redirect

A request is a **full clone** when `haves`, `wants`, `bookmarks` and
`proposals` are all empty and `skip_tags` is false. A full clone therefore
carries no proposal refs. For a full clone the server MAY answer:

```text
303 See Other
Location: clones/{hash}
```

`hash` is the lower-case hex SHA-256 of the complete response body (header
and pack) that the server stored. The location is relative, so against
`…/fetch` it resolves to `…/clones/{hash}`, which also works behind
path-rewriting proxies.

* Clients MUST follow the redirect with a GET, as HTTP clients do by
  default.
* If the GET answers `404 clone_expired`, the client repeats the POST once.
* The snapshot's view is consistent. Its `op_seq` may be older than the
  latest operation if only operations that change neither bookmarks nor
  tags, such as compaction or proposal ref updates, happened since.

The reference server redirects whenever the clone cache is enabled. It
builds the snapshot on first request, once for all clients that ask for the same
view, then redirects. A build ends five minutes after the last of them left. When it
takes more than 15 seconds or fails, or 8 others run, the server streams the response
with `200`, once the caller has a place for it (`503 uploads_busy`, §4.5). If the body
grows past the cache limit (default 256 MiB), the server streams the response
directly with `200` instead, and doesn't try to build a snapshot again until a
prune, or until the clone has fewer commits. Snapshots are shared by all cloners, so they never contain an abort record.

### 5.7 `GET …/clones/{hash}`

* `hash` MUST be 64 lower-case hex characters, else `400 bad_clone_id`.
* `200` with the stored body, `Content-Type: application/x-shelter-fetch`,
  `ETag: "{hash}"`, and the `Cache-Control` of what never changes (§4.4).
* A matching `If-None-Match` (§4.8) gets `304 Not Modified` while the
  snapshot exists.
* `404 clone_expired` once the snapshot is deleted, conditional or not.

*(Reference behavior.)* The pointer key is `hex(BLAKE3(View{op_seq: 0,
bookmarks, tags} as protobuf)[0..16])`, so it depends only on bookmarks and
tags, the refs a full clone sends. The Git HTTP clone cache uses the same key.
The body is written before the pointer. When a new snapshot is built, older
pointers are deleted at once and older bodies after a grace of 600 seconds.

### 5.8 `POST …/has`

Request: `HasRequest`. Response: `HasResponse`.

* `bitmap` has `ceil(n / 8)` bytes for `n` IDs.
* Bit `i % 8` (LSB first) of byte `i / 8` is set iff the server has
  `commit_ids[i]` **published**. Unpublished uploads don't count. By §2.8
  the bit stands for the whole closure.
* IDs of the wrong length are simply absent. Without credentials, so are
  commits that no bookmark, tag, or proposal ref reaches.
* A request MUST list at most 50,000 IDs. More answer `413 too_large`, so
  clients split larger sets into several requests.
* Clients SHOULD check that the bitmap length is `ceil(n / 8)`.

### 5.9 `GET …/objects/{kind}/{id}`

Returns one published object's payload, `Content-Type:
application/octet-stream`. It is meant for debugging, web frontends and
future lazy fetching.

1. `kind` ∈ `commit|tree|file|symlink`, else `400 bad_kind`.
2. `id` is hex (either case accepted) decoding to `object_id_length` bytes,
   else `400 bad_object_id`.
3. Unknown object: `404 object_not_found`. Without credentials, so is a commit
   that isn't public (§7.2), and every other kind is `401 unauthorized`.
4. Every success and `304` carries
   `ETag: "{lower-case hex id}"`, `Vary: Accept-Encoding`, and the
   `Cache-Control` of what never changes (§4.4).
5. A matching `If-None-Match` (§4.8) answers `304`.
6. If the request accepts `zstd` and the server stores the object as a zstd
   frame, the body is that zstd frame with `Content-Encoding: zstd`.
   "Accepts" means some `Accept-Encoding` element names `zstd`
   (case-insensitive) without a `q=0` parameter. Otherwise the body is the
   raw payload.

A malformed path such as `objects/tree` without an ID answers
`405 method_not_allowed` in the reference server.

### 5.10 `POST …/packs`

Uploads a pack without publishing it.

* Query: `base=ID`, repeated. Each names an earlier upload to **this
  project**, published or not, whose objects may serve as delta bases. Every
  upload loads the lists of their objects, so clients SHOULD name only packs that
  its deltas need. Other query parameters, except `project_id` (§5), are ignored.
* Body: a pack, at most `max_pack_size` bytes.
* Response: `PackUploadResponse`.

#### 5.10.1 Validation algorithm

```text
load every base pack: malformed ID → 400 bad_pack_id; never uploaded → 400 unknown_pack
                      (already-published base packs are skipped)
check magic/length/header, then the trailer checksum      → 400 bad_pack
for each frame in order:
    received += 1
    len(id) ≠ L or (delta and len(base_id) ≠ L)           → 400 bad_object_id
    size over the limit of the kind (§3.9)                → 400 bad_pack
    a limit of the whole pack exceeded (§3.9)             → 413 too_large
    if delta: base payload from, in order:
        an earlier frame of this upload, a published object, an object of a base pack
        none                                              → 400 missing_delta_base
        larger than 2^27 bytes together with the payload  → 400 bad_pack
    decode (zstd failure, size mismatch)                  → 400 bad_pack
    SHA-1 check                                           → 400 object_id_mismatch
    commit: §2.6 decode    tree: §2.5 decode    symlink: UTF-8   → 400 bad_object
    commit: more conflict labels than root_tree terms     → 400 too_many_sides
    if (kind, id) seen earlier in this upload, or already published:
        don't store it again
at the end record: data after it, or count mismatch       → 400 bad_pack
```

Every frame is validated, including frames of objects the server already
has, so an accepted upload contains no invalid frame. Validation completes
before anything is stored, so a failed upload stores nothing.

The reference server writes the body of a larger upload to a file, and decodes a
few uploads at a time, in turns. It stops when the client leaves.

#### 5.10.2 Response

| Field | Meaning |
| --- | --- |
| `pack_id` | ID of the stored pack. `""` if no new object was stored (empty pack, or all objects already published). |
| `objects_received` | Frames in the upload, duplicates included. |
| `objects_stored` | New objects stored. |
| `commits_stored` | New commits stored. |

#### 5.10.3 Pack ID contract *(interop)*

* A pack ID is 64 lower-case hex characters.
* Clients MUST treat it as opaque. It is not derived from the uploaded bytes,
  and a client cannot predict it.
* Uploading the same new objects again yields the same ID in the reference
  server, so retries are idempotent.
* An upload publishes nothing. Its objects become visible to `has`, fetch and
  the object endpoint only when a push that names it is accepted and writes
  an operation.
* A server MAY delete unpublished uploads after a grace period. The reference
  server waits 24 hours, matching the client's reuse window (§7.6.6). It also
  deletes packs that a compaction or a prune replaced, 10 minutes later. Naming a
  deleted pack answers `400 unknown_pack`; a client that needs its objects uploads
  them again.
* The uploads of one user that no push has published have at most 128 GiB
  together, as stored, over all projects, inline packs included. Another upload answers
  `413 upload_quota` until a push publishes some, or they are deleted. Operators
  can set another limit.

#### 5.10.4 Reference stored pack *(reference behavior)*

The reference server re-frames each upload into a stored pack. Every object
gets a full frame (raw or zstd, never a delta). An uploaded delta is
recompressed with plain zstd for the full frame, and the uploaded delta frame
is kept beside it when smaller. The stored file is:

```text
file   = "SHSP" ‖ 0x01 ‖ u24le(memory) ‖ u64le(len(index)) ‖ index ‖ pack
index  = PackIndex protobuf (storage.proto)
pack_id = hex(SHA-256(file))
```

See [../storage.md](../storage.md) for the rest of the layout.

### 5.11 `POST …/push`

Request: `PushRequest`. Response: `200 PushResponse` whenever the updates
were evaluated, or an error.

#### 5.11.1 Request semantics

| Field | Meaning |
| --- | --- |
| `packs` | Pack IDs from `…/packs` to publish. Those already published are ignored for as long as the server has them (§5.10.3). |
| `pack` | Optional inline pack, ingested like §5.10 with `packs` as its `?base=` list. |
| `bookmarks`, `tags` | Compare-and-swap updates. |
| `proposals` | Compare-and-swap moves of existing proposal refs (§2.10). A push never creates or deletes one. |
| `description` | Stored in the operation log. Empty means a generated description. The log keeps at most 4,096 bytes: of a longer text, the start up to a character boundary, ending in `…`. |
| `client` | Free-form, unauthenticated, stored as given, a long one shortened like `description`. The reference client sends `shelter-cli/0.1.0 jj/0.44.0`. |
| `capabilities` | Response features the client handles (§4.9). None are defined for push in version 1. |

In a `RefUpdate`, unset `expected` means "the ref must not exist", unset
`new_target` means "delete the ref", and `force` skips the `expected` check.

#### 5.11.2 Server algorithm

```text
0. More than 10,000 updates or 4,096 packs            → 413 too_large
   The commits and object lists of the unpublished packs, or those of the project
   together with them, need more memory than the server allows
                                                    → 413 too_large
1. For every update (bookmarks, then tags, then proposals), validate
   expected and new_target if set (§2.11)          → 400 bad_ref_target, nothing evaluated
   message: "{field} of {bookmark|tag|proposal} \"{name}\": {reason}"
2. If pack is non-empty:
     len(pack) > max_inline_pack_size               → 413 too_large
     ingest it (§5.10) with bases = packs           → any §5.10 error
3. Serialize with other pushes to this project. Repeat at most 5 times:
   a. Reload the latest operation (another process may have written one).
   b. overlay = unpublished packs among `packs` + the inline pack
                                                    → 400 bad_pack_id / unknown_pack
   b'. Check the parents and sides of the overlay's commits that the server
       doesn't have (§6.1.6), which no later step may follow before
                                                    → 400 too_many_parents /
                                                      too_many_sides
   c. Evaluate every update (§5.11.3).
   d. Check prefix conflicts (§5.11.4).
   e. If any result is STALE or INVALID: reject (§5.11.5).
   e'. More bookmarks and tags than before, and than 50,000
                                                    → 400 too_many_refs
   f. If no result is UPDATED: accept without writing (§5.11.5).
   g. Verify closure (§5.11.6)                       → 400 missing_object /
                                                      tree_too_deep / path_too_long
   g'. Apply the rules of protected bookmarks (§5.11.6b)
                                                    → 403 trunk_push_forbidden /
                                                      409 bookmark_pinned /
                                                      unsigned_commits / trunk_rule
   h. Write operation seq+1 only if absent, and only if the bookmarks that
      releases pin and those that deploy are still those of (g'): exactly one
      writer creates a given sequence number. Otherwise continue at (a).
   i. Publish the overlay packs and return accepted.
4. → 409 concurrent_push
```

The messages of (b') are
`commit {hex}: {n} parents are more than the 1000 allowed` and
`commit {hex}: a conflict of {n} sides has more than the 1000 allowed`. No push
can publish a pack with that commit, so the server drops it at once, as
in §5.11.6. Whatever else reads uploaded packs before they are published, for
example to open a proposal from them, makes the same check first.

The reference server does the work of (b') and (g) before it takes the lock of
step 3, as it can take hours, and reports its outcome in the order above. It goes
on when the client leaves. A request waits for it for 20 seconds, and then answers
`503 packs_checking`. The client MUST then send the same request, with the same
packs, again after a short wait, as often as it gets this answer. It finds the
running check, or its result, which is kept for an hour, unless the server restarts,
the project is pruned or compacted, or 32 later checks of the caller have ended.
Otherwise the check runs again. The answer has published
nothing, and the same holds for a proposal or a scratch run that names packs. What
the caller may do (their access to the project, §5.11.3 and §5.11.6b) is read
inside step 3, so a ban or a lost role also stops a push that is already running.

#### 5.11.3 Evaluating one update

Updates are evaluated in request order, bookmarks first, then tags, then
proposals, each against the current view of its own kind. `actual` is the
current target, or unset.

| Step | Check | Outcome on failure | Message |
| --- | --- | --- | --- |
| 1 | the name is valid (§2.10) | `INVALID` | `invalid ref name` |
| 2 | the name hasn't appeared earlier among updates of the same kind | `INVALID` | `ref updated twice in one push` |
| 2a | a bookmark update that creates a ref (`actual` unset, `new_target` set) doesn't use a reserved name: `pr-N`, or a name whose first `/`-component is `pr-N` (§2.10) | `INVALID` | `bookmark name {name} is reserved for proposal refs` |
| 2a′ | a bookmark or tag update that creates a ref doesn't use a name of 40 hex digits (§2.10) | `INVALID` | `{kind} name {name} looks like a commit ID` |
| 2b | a proposal update's name has the form `pr-N` | `INVALID` | `proposal ref names have the form pr-N` |
| 2c | …the proposal ref exists (`actual` set) | `INVALID` | `proposal {name} does not exist; proposals are opened through the REST API` |
| 2d | …`new_target` is set | `INVALID` | `proposal refs cannot be deleted by a push; close the proposal instead` |
| 2e | …the caller may update the proposal (its author or a project maintainer) | `INVALID` | `not authorized to update proposal {name}` |
| 2f | …`force` is not set | `INVALID` | `proposal refs cannot be force-pushed; push with the expected target` |
| 3 | `new_target`, if set, is resolved | `INVALID` | `conflicted ref targets cannot be pushed` |
| 4 | …and is not the root commit | `INVALID` | `refs cannot point at the root commit` |
| 5 | …and is published or among the overlay's commits | `INVALID` | `commit {hex} is not on the server and not in the pushed packs` |
| 6 | if `new_target == actual`, the outcome is `UNCHANGED` regardless of `expected` and `force` | n/a | `""` |
| 7 | unless `force`, `expected == actual` | `STALE` | `the ref changed on the server; fetch first` |
| 8 | the outcome is `UPDATED` | n/a | `""` |

Step 6 makes a retried push succeed after its response was lost. Deleting a
ref that doesn't exist is `UNCHANGED`.

Every result carries `name`, `kind`, `outcome`, `actual` and `message`, in
request order.

Steps 2c–2f make proposal refs server-owned: the server creates `pr-N` when
the proposal is opened (through the REST API, not the protocol) and deletes
it when the proposal is merged or closed, each in its own operation, so a
push racing a close fails its compare-and-swap. A proposal update is always a
compare-and-swap, so it can't silently overwrite a server-side rebase.

#### 5.11.4 Prefix conflicts

Build the view the push would produce by applying every `UPDATED` change.
Then, for each `UPDATED` result that **creates** a ref (`actual` unset and
the name present afterwards), look in the resulting view of the same kind
for:

* a ref whose name equals the new name cut at any `/`, or
* a ref whose name starts with `{new name}/`.

If one exists, the result becomes `INVALID` with message
`conflicts with {bookmark|tag|proposal} {other}`. Only the result matters, so one
push may delete `a` and create `a/b`.

#### 5.11.5 Responses

| Case | `accepted` | `op_seq` | `message` | Results | Side effects |
| --- | --- | --- | --- | --- | --- |
| Any `STALE` or `INVALID` | false | current seq | `push rejected; no refs were updated` | `UPDATED` and `UNCHANGED` become `NOT_ATTEMPTED` | none; packs stay unpublished |
| Only `UNCHANGED` | true | current seq | `everything up to date` | as evaluated | none; packs are not published |
| At least one `UPDATED` | true | new seq | `""` | as evaluated | operation written, packs published |

When no operation is written, `op_seq` is the operation the updates were
evaluated against. An all-`UNCHANGED` push leaves its packs unpublished
because no ref points into them. Every target is already on the server, and
nothing else needs the objects.

The generated description, used when `description` is empty, is
`push: ` followed by a comma-separated list of
`{create|delete|move} [tag |proposal ]{name}`, one entry per changed ref, for
example `push: move main, create tag v1`.

#### 5.11.6 Closure verification

Before writing, the server checks every commit in the overlay that it
doesn't already have:

1. Order the new commits parents first. Every parent MUST be a new commit or
   a published commit, else `400 missing_object` with
   `push is incomplete: commit {hex} has missing parent {hex}`.
2. Run the planner (§6.1) over the new commits in that order **without
   hints**. A commit or tree the planner can't read answers
   `400 missing_object`.
3. Every planned object MUST be published or in the overlay, else
   `400 missing_object` with `push is incomplete: {kind} {hex} (at {path}) is missing`.
4. No new commit may add a folder that is nested too deep, or a path that is
   too long (§6.1.5), else `400 tree_too_deep` with
   `commit {hex}: the folder {path} is nested more than 512 folders deep`
   (or `… and those around it have more than 2000000 entries together`), or
   `400 path_too_long` with
   `commit {hex}: the path {path} is longer than 4096 bytes`. The middle of a
   long `{path}` is left out. No push can publish a pack with that commit
   then, so the server drops it at once instead of after the upload grace
   period: naming it again answers `400 unknown_pack`. The other packs of the
   push stay.

By the argument in §6.1.4 this proves the closure invariant for the new
commits. A client's planner MAY skip more than the server's, for example
objects the server has elsewhere, because step 3 accepts any published
object.

A server MAY pass hints to the planner in step 2, for example published
commits with the same change ID as a new commit. Any published commit is a
valid hint, because the server holds its closure. Hints make the check read
fewer trees for rewritten commits. They don't change its outcome, since the
planner only skips objects the server has.

#### 5.11.6a Proposal history pins *(reference behavior)*

The reference server keeps the history of proposals readable after their
refs moved: it keeps a set of **pinned commits**, never part of a `View` and
never fetched, that prune keeps like ref targets. An operation written by a
push pins (records in its `added_pins`) the commits of:

* the old target of every proposal ref,
* the old target of every bookmark that is an open proposal's source, and
* the old target of every bookmark that is an open proposal's target,

that the push deletes or moves to a commit that doesn't descend from it. A
fast-forward pins nothing, since the old target stays reachable from the new
one. Pushes pin whoever the caller is. Only commits not
pinned yet are recorded.

Server-side operations (opening, closing and merging proposals, publishing a
release, and setting the wiki version of one) may pin further commits. Operations store only these deltas; the pin set is kept
beside the operation log and survives compaction, prune, edits and moves. Pins
last forever unless an operator removes them with `shelter-server unpin`
(recorded as the operation's `removed_pins`), after which a prune can remove
the commits (see `docs/storage.md`).

#### 5.11.6b Protected bookmarks *(reference behavior)*

The protected bookmarks of a project are its default bookmark ("trunk"), the
**deploy bookmarks** of its deploy settings, whose pushes run the project's
effects with its secrets, and, in a project's wiki (§2.9), every bookmark that a
published release of the project **pins** as its version of the wiki. Direct pushes to them follow the
project's settings; a wiki has those of its parent. Pushes to any other
bookmark are open to every user who can read the project.

An update of a protected bookmark that the evaluation
found `UPDATED` (a create, move or delete) is allowed only when the project
allows direct admin pushes (`trunk_moved_by_admin_push`) **and** the caller is
a project admin: a server administrator, the project's owner, or a
collaborator with the accepted role `admin`. Otherwise the whole push fails
with `403 trunk_push_forbidden`, message
`pushing {bookmark} needs a project admin, with direct admin pushes allowed in the project settings; open a proposal instead`,
where `{bookmark}` is `the default bookmark {name}`,
`the deploy bookmark {name}`, or
`the bookmark {name}, pinned by the release {tag},`.

Nobody can delete a pinned bookmark, whether or not it is the default one:
the whole push fails with `409 bookmark_pinned`, whoever the caller is. A
maintainer can give the release another version, or none, through the REST API
or the web. A bookmark is protected from the moment that the first release
pins it until the last one no longer does.

When an allowed push creates or moves a protected bookmark, its **landing
commits** are those reachable from the new target and not from the old one
(for a create, every commit reachable from the new target except the root
commit). With `trunk_merge_changes_signed`, every landing commit must carry a
verified signature: an SSH signature (jj's `ssh` signing backend; the Git
`gpgsig` header with an `-----BEGIN SSH SIGNATURE-----` block, namespace
`git`) that is cryptographically valid and made by a public key registered to
an active Shelter user or, when the project accepts it
(`trunk_merge_server_signed`), by a signing key of the server that is not
revoked. The server's signature counts only while the server has a record of
the commit, and while everyone whose signed work it replaces is active and has
the key they signed with registered. OpenPGP and X.509 signatures count as
unverified.
With `trunk_merge_no_conflicts`, no landing commit may be conflicted. A
violation fails the whole push with `409 unsigned_commits` when a landing
commit has no verified signature, else with `409 trunk_rule`, message
`{bookmark} only takes commits that follow its rules; not signed with a verified key: {hex}, …; conflicted: {hex}, …`
(each part only when it applies). Each part names at most 10 commits, followed by
` and {n} more ({total} in all)`. A delete lands nothing. Nothing is written
on either error, so a client can fix the commits and push again.

Proposal merges are not pushes: the server moves the target bookmark itself,
after the proposal's own merge gates, also when it is protected. A merge
never deletes or moves a protected bookmark that is its source.

Which bookmark is the default, and these rules, are themselves changed only by
a project admin: a `PATCH` that changes `default_bookmark` needs one
(§5.13.1), and the reference server's web settings refuse a change of the
trunk bookmark or of any trunk rule by anyone else, so a maintainer cannot
bypass the rules by pointing trunk at another bookmark or turning them off.

#### 5.11.7 Linearizability *(interop)*

Pushes are atomic and linearizable per project, across any number of
server processes. A push applies all of its updates or none. A successful
push's `op_seq` is exactly one more than the operation its evaluation read.

### 5.12 `GET …/ops?limit=N&before=S`

Response: `OperationLog`, newest first.

* `limit` defaults to 20 and is clamped to 1–1000.
* Without `before`, the log starts at the latest operation. With `before=S`
  it starts at `min(S − 1, latest)`. `before=0` returns an empty log.
* Operation 0 is the project's creation.
* Each `RefChange` names the ref's `kind`: bookmark, tag or proposal.
* Operation descriptions written by the reference server itself are
  `create project`, `compact N packs`, `prune`, `edit project` and
  `move project from {old path}`. Compaction and prune change `op_seq` and
  the pack list but not the view; edits and moves change neither the view's
  refs nor the pack list.
* After a move, the log at the new path holds every operation the project
  had, with unchanged sequence numbers, followed by the move.

### 5.13 `PATCH …` (update or move)

Request: `UpdateProjectRequest`. Response: `200` with the updated
`ProjectInfo`, whose `path` is the new path after a move.

#### 5.13.1 Validation, in order

| Check | Error |
| --- | --- |
| `{path}` is valid (§2.9) | `400 bad_project_path` |
| The body decodes | `400 bad_message` |
| The project exists | `404 project_not_found` |
| The caller maintains the project (a server administrator, its owner, or an accepted `admin` or `maintainer` collaborator) | `403 forbidden` |
| `default_bookmark`, if set (`""` → `main`) and not the current default bookmark, is changed by a project admin (a server administrator, its owner, or an accepted `admin` collaborator; §5.11.6b), message `only project admins can change the default bookmark of {path}` | `403 forbidden` |
| If `path` is set and not `{path}`, the caller is the project's owner or a server administrator, message `only the owner of {path} or a server admin can rename or move it` | `403 forbidden` |
| `path`, if set and not `{path}`, has the first segment of `{path}` or the caller's username, or the caller is a server administrator | `403 forbidden` |
| `project_id` is empty or 16 bytes | `400 bad_project_id` |
| `project_id` is empty or the project's ID | `409 project_id_mismatch` |
| `path`, if set, is valid (§2.9) | `400 bad_project_path` |
| If `path` is set and not `{path}`, neither of them is a subproject path | `400 bad_project_path` |
| `default_bookmark`, if set (`""` → `main`), is a valid ref name | `400 bad_ref_name` |
| `description`, if set and changed, has at most 2,048 bytes | `400 bad_description` |
| `path`, if set and not `{path}`, has no project | `409 project_exists` |

#### 5.13.2 Semantics

* **Guard.** A non-empty `project_id` makes the request apply only to that
  project. A client SHOULD send the ID it recorded for the URL, so it never
  changes a project that took over the path after a move or delete.
* **Fields.** Unset fields keep their value. `description = ""` clears the
  description. `default_bookmark = ""` means `main`, as at creation. The
  object format, `project_id` and `created_at_millis` never change.
* **No-op.** A request that sets no field, or only sets fields to their
  current values and `path` to `{path}`, answers the current `ProjectInfo`
  and changes nothing.
* **Edits.** A changed `description` or `default_bookmark` is visible to
  every later request. The reference server records it as an operation
  `edit project` with an unchanged view, so `op_seq` and the view's ETag
  advance.
* **Moves.** With `path` set to another path, the project moves there on
  the same server. It keeps `project_id`, `created_at_millis`, its refs, its
  stored objects and its operation log; `op_seq` continues from the old
  path. The response is the moved project's `ProjectInfo`. Changes to
  `description` and `default_bookmark` in the same request apply to the
  moved project.
* **Subprojects** (§2.9) of a moved project move with it: `{path}+slug`
  becomes `{new path}+slug`, and the rest of this section applies to each of
  them. If one of the new paths has a project, the request answers
  `409 project_exists` and nothing moves.
* **After the response** to a move, `{path}` answers
  `404 project_not_found` on every endpoint and is free: creating a project
  there makes a new project with a new `project_id`. The new path serves the
  project on every endpoint.
* Uploads not yet published by a push (§5.10) need not move. A push at the
  new path naming them fails with `400 unknown_pack`, and the client uploads
  again (§7.6.6). Clone snapshot URLs (§5.7) of the old path stop working;
  clients repeat the fetch at the new path.

#### 5.13.3 Concurrency *(interop)*

* Edits and moves are linearizable with pushes. A push either completes
  before the move, and its refs and objects move along, or fails.
* A server MUST NOT accept a push at the old path after it has sent the
  move response, including through other server processes that share the
  storage. An upload racing the move may still succeed, but no push can
  publish it at either path.
* While a move runs, requests at the old path MAY fail with
  `404 project_not_found`, and requests at the new path answer
  `404 project_not_found` until the move is complete. A request already in
  flight on a project that is moved or deleted MAY fail with
  `404 project_not_found`. It never fails with `500 internal` for that
  reason, and never observes a partially copied project.
* Of concurrent moves of one project to different paths, at most one
  succeeds; the others answer `404 project_not_found` or
  `409 project_exists`. Concurrent moves to the same path may all answer
  the moved project.
* *(reference behavior)* A move is one database transaction that changes
  the paths of the project and its subprojects, records the
  `move project from {old path}` operation in the log of each, and keeps
  every pack and operation where it is, because storage is keyed by
  `project_id`. It is atomic: a request sees the project at the old path
  or at the new one, never at both or neither.

#### 5.13.4 Clients

Clients identify a project by its `project_id`, not its URL. After a move,
a client re-points the remotes that recorded the project at `{path}` and
its `project_id` to the new URL and keeps their remote-tracking bookmarks.
Other clones only see `404 project_not_found` at the old URL. Pointing such a
remote at the new URL (`shelter remote set-url`) keeps its bookmarks because
discovery finds the same `project_id` there (§7.1).

### 5.14 `DELETE …` (schedule the deletion)

`DELETE /api/shelter/v1/projects/{path}[?project_id=HEX]`. Response:
`202 Accepted` with a `ProjectDeletion`, whose `delete_at_millis` says when
the project is deleted.

| Check, in order | Error |
| --- | --- |
| `{path}` is valid (§2.9) | `400 bad_project_path` |
| The project exists | `404 project_not_found` |
| The caller maintains the project (§5.13.1) | `403 forbidden` |
| `project_id`, if present, is 32 lower-case hex characters | `400 bad_project_id` |
| `project_id`, if present, is the project's ID | `409 project_id_mismatch` |

Other query parameters are ignored. `project_id` is the guard of §5.13.2.

* The request deletes nothing itself. The server deletes the project once the
  deletion is due. The reference server waits seven days, and the project's
  settings on the web schedule and cancel the same deletion. No request
  deletes a project at once.
* The request is idempotent: while a deletion is pending, it answers the date
  that is set, and never moves it. After a cancellation (§5.15), a new request
  starts a new delay.
* *(reference behavior)* The deletion holds only while the user who requested it last maintains the
  project and isn't banned. Otherwise the project stays, and a new request starts a new delay.
* Until then the project works as before, on every endpoint. The schedule
  belongs to the `project_id`, so it stays with the project when it moves.
* Deletion removes the project's refs, operation log and stored objects.
  It cannot be undone.
* Its subprojects (§2.9) are deleted with it, whether or not they have a
  deletion of their own. Deleting a subproject leaves its parent as it is.
* After the deletion, every endpoint at `{path}` answers
  `404 project_not_found`, and the path is free: creating a project there
  makes a new project with a new `project_id`.
* The rules of §5.13.3 apply: deletion is linearizable with pushes, a server
  MUST NOT accept a push at `{path}` after it, and requests in flight MAY
  fail with `404 project_not_found`.
* *(reference behavior)* Deletion is one database transaction that removes
  the records of the project and its subprojects and releases their packs and
  clone snapshots; asset collection removes their bytes later. A stopped
  server leaves all of them either intact or deleted. Deletions that came due
  while the server was stopped run at its next start.
* Object and clone snapshot responses are cacheable forever by the client
  that fetched them (§5.7, §5.9); clients keep what they already cached.

**Compatibility.** A server that schedules deletions advertises
`scheduled-deletion` (§4.9). Earlier servers deleted the project at once and
answered `204 No Content`. A client from that time takes any `2xx` as done:
against a server that schedules, it reports the project as deleted although it
stays until it is due, and it can't show the date or cancel. Cancel in the
project's settings on the web, or with a newer client. A newer client MUST NOT
send the request to a server without the capability if it promises a delay to
its user.

### 5.15 `DELETE …/deletion` (cancel the deletion)

`DELETE /api/shelter/v1/projects/{path}/deletion[?project_id=HEX]`. Response:
`204 No Content` with an empty body, also if no deletion is pending.

The checks and the guard are those of §5.14. A cancellation is linearizable
with the deletion: either it answers `204` and the project stays, or the
project is gone and it answers `404 project_not_found`. Cancelling the deletion
of a project changes nothing for a subproject that has a deletion of its own,
and the other way round.

---

## 6. Algorithms

### 6.1 Object planner *(interop for its guarantees)*

The planner answers one question. Given commits the receiver lacks, which
objects must be sent, in what order, and against which delta base? The
reference implementation runs the same planner in three places:

* the client, to build push packs;
* the server, to build fetch responses;
* the server, to verify push closure.

Interoperability depends on its guarantees (§6.1.4), not on byte-identical
output. A different planner is fine if it keeps them.

#### 6.1.1 State

| Variable | Scope | Content |
| --- | --- | --- |
| `emitted` | whole transfer | set of `(kind, id)` already planned |
| `known_roots` | current commit | root-tree terms of parents and hints |
| `new_roots` | current commit | root-tree terms then extra trees, deduplicated |
| `moves` | current commit | move sources, built lazily |

#### 6.1.2 Pseudocode

```text
add_commit(C, hints):
    if C == root or (commit, C) ∈ emitted: return
    c = read_commit(C)
    require len(c.root_tree) odd
    B = []                                       ordered, deduplicated
    for P in c.parents, P ≠ root: append each term of read_commit(P).root_tree to B
    for H in hints, H ≠ root, H ≠ C: append each term of read_commit(H).root_tree to B
    known_roots = B
    new_roots = dedup(c.root_tree ++ c.extra_trees)
    moves = unset
    for T in new_roots: walk("", T, B)
    emit(commit, C, "", base = first parent if it isn't root)

has_tree(T, bases) = T == empty_tree or T ∈ bases or T ∈ known_roots
skips(T, bases)    = has_tree(T, bases) or (tree, T) ∈ emitted

walk(path, T, bases):
    if skips(T, bases): return
    t = read_tree(T)
    base_trees = [read_tree(b) for b in bases if b ≠ empty_tree]
    for entry (name, value) in t, in tree order:
        same = values of `name` in each base tree (§2.5.5), in base order
        child = join(path, name)
        match value:
          tree S:
            sub = [tree IDs in same]
            if skips(S, sub): continue
            if sub empty and is_move_source(tree, S): continue
            walk(child, S, sub)
          file F:
            if (file, F) ∈ emitted: continue
            if some file in same has ID F: continue
            base = first file ID in same, if any
            if base is none and is_move_source(file, F): continue
            emit(file, F, child, base)
          symlink L:
            if some symlink in same has ID L: continue
            if (symlink, L) ∈ emitted: continue
            if no symlink in same and is_move_source(symlink, L): continue
            emit(symlink, L, child, base = none)
          submodule: skip
    emit(tree, T, path, base = first b in bases with b ≠ empty_tree)

emit(kind, id, path, base): if (kind, id) ∉ emitted: add it; append item
```

Items are taken out incrementally after each commit, so a sender can stream
them. `emitted` persists across the whole transfer.

#### 6.1.3 Move sources

Move sources are the objects of the base trees that are not at the same path
in the new trees. They let a renamed or moved object be skipped. They are
computed at most once per commit, on the first `is_move_source` call, and
never when `known_roots` is empty.

```text
find_move_sources():
    objects = {}; unexpanded = []; budget = 4096
    stack = [("", R, known_roots) for R in new_roots]; visited = {}
    while stack:
        (path, T, bases) = pop
        if has_tree(T, bases) or T ∈ visited: continue
        visited += T
        t = read_tree(T); base_trees = [read_tree(b) for b in bases if b ≠ empty_tree]
        for base_tree in base_trees, for base entry (name, v) in it:
            n = value of `name` in t
            moved = n absent
                 or (v tree,      n tree)      → false
                 or (v file,      n file)      → v.id ≠ n.id
                 or (v symlink,   n symlink)   → v ≠ n
                 or v submodule                → false
                 or kinds differ               → true
            if moved: add(join(path, name), v)
        for each tree entry (name, S) of t: push (join(path, name), S, [tree IDs named `name` in base_trees])

add(path, v):  tree S → if (tree, S) newly added: unexpanded.push((path, S))
               file F → objects += (file, F);  symlink L → objects += (symlink, L)

is_move_source(kind, id):
    loop:
        if (kind, id) ∈ objects: return true
        if budget == 0 or unexpanded empty: return false
        (path, S) = unexpanded.pop()              LIFO
        if S == empty_tree: continue
        budget -= 1
        for entry (name, v) of read_tree(S): add(join(path, name), v)
```

A budget that runs out only means some moved objects are sent again.

#### 6.1.4 Guarantees

1. **Completeness.** Let the receiver have the closure of every parent and
   hint of C, or have received them earlier in this transfer. Then after
   C's items arrive, the receiver has C's closure.
2. **Base availability.** Every suggested base is an object the receiver
   has under (1), at a matching kind.
3. **Order.** Items come in dependency order (§3.6).

The skip rules are safe because every base tree comes from a parent or hint
the receiver holds with its closure. An object found at the same path, in a
known root, or among move sources is therefore reachable from something the
receiver has. Kinds must match, because a file and a symlink with equal
bytes are different objects.

The rule is conservative. A revert, a cherry-pick or a copy that keeps its
source re-sends content the receiver has elsewhere. Receivers MUST tolerate
that.

#### 6.1.5 Folder and path limits

A planner whose output becomes a push, in the client and in the closure check
(§5.11.6), refuses a commit that adds

* a folder nested in more than 511 others: `a/b/f` is a file in two nested
  folders, and 512 are allowed; or
* a path of more than 4,096 bytes, counted from the root of the commit with
  its slashes.

A planner that builds a fetch response has no such limits. No planner may use
stack in proportion to the depth of a tree, because the depth is the choice of
whoever pushes it.

Only what a commit *adds* counts:

* A path that a base tree has is not checked again. So a project that holds a
  deeper tree from before can still be pushed to, and the tree removed.
* A tree that the walk skips although no base has it at this path (it was
  moved, or is planned already) can be deeper here than where it was checked.
  Record how many folders and path bytes were left at that place. If fewer are
  left here, measure the tree: its deepest folder and longest path, remembered
  per tree ID, so each tree is read at most once. Trees that stay where they
  are, or move without getting deeper or longer paths, cost no reads.
* The `.jjconflict-*` folders at the top of the Git tree of a conflicted
  commit (§2.6) hold whole root trees, and each counts as a root. Otherwise a
  conflict between two commits at the limit couldn't be pushed. Where the same
  Git tree is the root tree of another commit, it is measured like any tree.

A folder of a new tree and the folders around it also have at most 2,000,000
entries together, because the walk holds them all at once.

Every planner, also one that builds a fetch response, SHOULD bound the memory of
the base trees it compares with. The reference planner holds at most 1,000,000
entries of them at once, and at most 1,000,000 move sources per commit. It leaves
out the bases that don't fit, the last parents and hints first. That is always
safe: it plans again what only those have, which receivers tolerate (§3.6).

512 is the deepest that every common client can read. Git built with MSVC stops
at 512 levels (`core.maxTreeDepth`; other builds stop at 2,048), and macOS opens
paths of up to 1,024 bytes, which is 512 folders with names of one character.
jj has no limit of its own. 4,096 bytes is Linux's `PATH_MAX`, more than macOS
opens. Real projects stay far below both.
Without the path limit, a few hundred folders with very long names make a pack
of some kilobytes whose paths fill gigabytes of memory.

#### 6.1.6 Parent and conflict limits

A planner whose output becomes a push refuses a commit with

* more than 1,000 parents, where one that is named twice counts twice;
* more than 1,000 conflict sides, which is a root tree of more than 1,999 terms; or
* more conflict labels than `root_tree` terms (§2.6). Such labels are all empty, or
  the commit would be malformed. jj ignores them, and never writes any.

It checks this before it reads the parents or trees of the commit, and a server
before any of its steps does (§5.11.2). A commit that the server has already is
not checked, so a project that holds one from before can still be read and
pushed to. A planner that builds a fetch response has no such limits.

The work to merge parents or to simplify a conflict grows with the square of
their number, and nothing can interrupt it. With 1,000 parents, the diff of a
merge takes the server about 0.1 s, and with 10,000 it takes 8 s. The largest
merge in the history of Linux has 66 parents. Merges of other merges can
still take more than that. No push is refused for it, but the server doesn't
show or rebase what goes past its [limits of merges](../operations.md#limits-of-merges):
its REST API answers `422 too_complex`. A merge of 1,000 commits that all
change the same line is a conflict of 1,000 sides, so the second limit has the
same number.

### 6.2 Fetch negotiation

The server computes `missing(wants, haves)`, the commits reachable from
`wants` but not from `haves`, on its commit graph.

* `gen(root) = 0`.
* `gen(c) = 1 + max(gen(p) for p in parents(c))`.
* The root commit is a node, but it is never returned.

```text
missing(wants, haves):
    flags = {}; heap = max-heap ordered by (gen, node index); interesting = 0
    mark(n, f):
        before = flags[n]; flags[n] |= f
        if n queued:      if before == WANT and flags[n] has HAVE: interesting -= 1
        elif before == 0: queue n; if flags[n] == WANT: interesting += 1
    mark(h, HAVE) for h in haves
    mark(w, WANT) for w in wants
    result = []
    while interesting > 0 and heap not empty:
        n = pop
        if flags[n] == WANT: interesting -= 1; if n ≠ root: result += n
        for p in parents(n): mark(p, flags[n])
    return result sorted by (gen, node index)       parents first
```

A node is popped only after every higher-generation node, so its flags are
final when popped. The walk stops once everything still queued is reachable
from a have. The cost is proportional to the answer plus a thin boundary.

Any algorithm that returns the same set in a topological order is
conforming.

### 6.3 Predecessor hints

jj rewrites commits often, through `describe`, `squash`, `rebase` and
`absorb`. A rewritten commit's tree is usually close to its previous version,
but that version isn't its parent. Hints feed previous versions into the
planner as extra bases. Both sides pick hints by change ID among commits the
receiver is known to have.

| Side | Hint pool | Cap |
| --- | --- | --- |
| Server, fetch | `missing(haves', wants)`, the client's commits outside the wanted history | first 10,000 |
| Client, push | `ancestors(old targets that the server confirmed) − ancestors(new targets)`, the commits being replaced | 10,000 |

Hints never affect correctness, because a hinted commit is always inside the
receiver's closure. The server's closure verification uses no hints.

### 6.4 Fetch frame selection *(reference behavior)*

The reference server never compresses on the fetch path. For each planned
item it copies a stored frame verbatim:

* the stored **delta frame** if its base equals the planner's suggested base,
  or the base was already sent earlier in this response under the same kind;
* the **full frame** otherwise.

Any server MUST ensure each delta frame it sends has a base the client has
(§3.4). The suggested base satisfies that by §6.1.4.

---

## 7. Client behavior

Sections 7.1–7.3 are needed for interoperability with deployed servers and
proxies. Sections 7.4–7.6 describe the reference client so a reimplementation
can match its user-visible semantics.

### 7.1 URLs and discovery

1. Accept only `http` and `https`. Refuse URLs with user info, a query or a
   fragment. Drop one trailing `/`. Refuse empty path segments.
2. For path segments `s1 … sn` with `n ≥ 2`, the project part is
   `s(n−1)/sn` and the server root is `origin/s1/…/s(n−2)`. The project part
   MUST be valid (§2.9) once each segment is percent-decoded. There is
   exactly one candidate.
3. A probe is `GET {root}/api/shelter/v1/info`. It succeeds when the status is 2xx,
   the content type is exactly `application/x-protobuf`, the body decodes as
   `ServerInfo`, and `api_versions` contains 1.
4. A non-empty `api_versions` without 1 means "Shelter, unsupported version".
   `401` is an authentication error and stops discovery. Anything else means
   "not here".
5. On success, `GET {root}/api/shelter/v1/projects/{path}` records
   `project_id`, the object format, the default bookmark and both pack limits.
   A recorded `project_id` identifies the project across moves (§5.13.4).

Server-only commands (project listing) have no project part. They probe the
roots `origin/s1/…/sk` for `k = 0 … n`, shortest first, and the first success
wins.

### 7.2 Credentials

* `info`, and reads of a public project (`GET` except `ops`, fetch, `has`, Git), need no
  credentials. Every other request needs an API token as
  `Authorization: Bearer {token}`, or as the password of HTTP `Basic` (the
  user name is ignored), which is how `git` sends it to the Git Smart HTTP
  routes of the reference server. Such a request without credentials, and any
  request with another scheme, or with a wrong, expired or revoked token answers
  `401 unauthorized` (the Git routes answer plain-text `401` with
  `WWW-Authenticate: Basic realm="Shelter"`, also in place of
  `503 visitors_busy`, as `git` sends its credentials only then), and so does an `Authorization`
  header that isn't visible ASCII. API tokens come from the web UI, from the
  device authorization grant (RFC 8628, `POST {root}/api/device/code` and
  `…/api/device/token`) that the CLI runs to sign in, or from
  `shelter-server token create`.
* Without credentials, only the public commits of a public project can be read:
  those that its bookmarks, tags, proposals, and published releases have in their
  history now. A commit that was moved away from answers like one that doesn't
  exist, however it is named.
* Authorization: a project that isn't public is read (`GET`, fetch, `has`,
  Git) by the authenticated users who may see it, and uploads need one of
  them too. Without credentials, such a project and a missing one both answer
  `401 unauthorized`. A create needs the owner segment of the path to be the
  caller's username, or a server administrator (§5.4). `PATCH` and `DELETE`
  need a project maintainer, and a `PATCH` that moves the project its owner or
  a server administrator (§5.13.1, §5.14). Bookmark and tag pushes are
  open to every authenticated user, except the default bookmark (§5.11.6b);
  proposal ref updates need the proposal's author or a maintainer (§5.11.3,
  step 2e).
* The client looks up credentials by `{root}/api/shelter/v1`. The longest stored
  server URL that is a prefix on a `/` boundary wins.
* A bearer token is sent as `Authorization: Bearer {token}`. A user name and
  password are sent as HTTP Basic.
* `SHELTER_TOKEN`, when non-empty, overrides stored credentials.
* Timeouts are 15 s to connect and 60 s without receiving data. Uploads
  (`packs` and `push`) instead fail when the server takes no data for 180 s, or
  gives no answer within 60 minutes after the body.

### 7.3 Object format and project check

Before every clone, fetch and push, compare all six `ObjectFormat` fields
(§2.2) with the local repository and stop on any difference.

Every project request of a remote carries the `project_id` recorded for it as
the guard `?project_id=`. With `409 project_id_mismatch`, stop: the project at
the path is another one, whose refs and history have nothing to do with the
remote-tracking refs, and which must not get the local history. Before a fetch,
a push or a new proposal, `GET` the project and record its default bookmark.

### 7.4 Clone

1. Discover (§7.1). Check that the default local format matches before
   touching disk.
2. Create a Git-backed jj repository, colocated per `git.colocate` (on by
   default), and compare formats.
3. Save the remote.
4. Fetch with an empty `FetchRequest`. That is a full clone, so expect a 303
   (§5.6.4). Don't record synthetic predecessors.
5. If `git.track-default-bookmark-on-clone` is true (the default), track the
   default bookmark.
6. Set the repository's revset alias `trunk()` to the default bookmark, since
   jj's own default only knows the usual names.
7. Create a working-copy commit on the default bookmark's target.

### 7.5 Fetch

#### 7.5.1 Request

| Field | Value |
| --- | --- |
| `haves` | Deduplicated added IDs of every remote bookmark and remote tag (all remotes), every local bookmark and every local tag, kept only if present in the local index; the heads that an earlier fetch received before it failed (§7.5.3) |
| `bookmarks` | `-b` names, else empty |
| `skip_tags` | `--no-tags` |
| `wants` | empty |
| `capabilities` | `["abort-record"]` |
| `proposals` | The refs `pr-N` of the tracked proposals |

In a shallow Git repository, some haves have ancestors that Git left out. The
client claims them all the same, since the server only relies on what a new
commit's parents have. If a received commit then lacks a parent, a delta its
base, or a ref of the answer or an entry of `wants` its commit, the client starts again with only the haves that have no shallow root
(`.git/shallow`) among their ancestors.

#### 7.5.2 Streaming import

1. Read until a complete `varint(len) ‖ FetchResponseHeader` is buffered.
   Reject `len` over 256 MiB.
2. Feed the rest into the pack decoder. For each frame:
   * resolve a delta base from recently received payloads (LRU of 64 MiB) or
     the local object database, else fail with "the server sent a delta
     against … which is missing locally";
   * decode with a 1 GiB size limit;
   * decode trees (§2.5) and commits (§2.6) to validate them;
   * fail if a parent of a commit was neither received nor is here;
   * before the first commit, write the empty tree;
   * write the payload into the Git object database, which computes the ID.
     A mismatch aborts.
3. After the trailer, the attempt succeeds. An abort record (§3.10) ends the
   fetch with the server's error.

#### 7.5.3 Resume

* A transport error, a stream ending before the trailer, or a `502`, `503` or
  `504` is an *interruption*. Pack errors, object errors, abort records and
  every other server error are fatal, and so is an interruption before the first
  byte of an answer.
* On interruption, retry. Wait 1 s before the first retry, and twice as long
  before each next one, up to 30 s. Give up after 6 retries in a row that
  brought no new commit. Before each retry, add to `haves` the
  heads of the commits received so far, meaning received commits that aren't
  a parent of another received commit. Frames arrive in dependency order, so
  each received commit's closure is complete.
* The header of the last attempt is the one applied.
* Received heads are registered with jj even when the fetch finally fails, and
  recorded in `.jj/repo/shelter/received/<remote>`, one hex ID per line. The
  next fetch adds those that jj still keeps from garbage collection to its
  `haves`. A fetch that succeeds removes the file.

#### 7.5.4 Applying the view

All of this happens in one jj transaction. The reference client delegates
bookmark import to jj-lib 0.44 (`git::import_some_refs`), without
`abandon-unreachable-commits`. It abandons and rewrites commits itself, and
implements tag import itself with the same rules. This section states those rules so a
client without jj-lib reaches the same result.

##### 7.5.4.1 Steps

1. Validate bookmarks. Each name MUST be valid (§2.10), each target
   resolved, and no name may repeat. With `partial`, ignore names that
   weren't requested.
2. Every bookmark target MUST exist locally as a commit, else fail with
   "… points to commit … which the server did not send".
3. Take `.jj/repo/shelter/refs.lock`, which every command holds while it changes
   refs, and load the repository as it is by then. If it has recorded a newer
   `op_seq` of the server than that of the view, fetch again under the lock and
   apply that answer: an older view would move refs back. If the server lost
   something that the repository knows, continue with §7.5.5.
4. Make the Git refs `refs/remotes/<remote>/*` match the bookmarks, only the
   requested names when partial. Delete first, so `a` can become `a/b`. A
   client that doesn't mirror Git refs skips this step. Each ref is
   compare-and-swapped from the value just read.
5. Apply the bookmark changes (§7.5.4.2) with kind *bookmark*.
6. Unless `skip_tags`, apply the tag changes with kind *tag*. Tags go second,
   so the bookmark pass still sees the old tag targets as pins, and the tag
   pass then abandons commits that only old tags reached.
7. Commit the transaction. Then rebase descendants of abandoned and rewritten
   commits (§7.5.4.6) and update the working copy if it moved.
8. Record the `op_seq` and the `restores` of the view with the remote, then release the lock.

Between steps 5 and 6, the tracked proposal refs are applied by the same rules
as untracked remote bookmarks, with one more pin (§7.5.4.4): the old target of a
ref that the server no longer has, unless
`GET /api/v1/projects/{path}/proposals/{n}` says `merged`. For a proposal that
merged, or whose ref moved, the answer also lists the merged groups. An old
commit whose change is in one of them, and that §7.5.4.5 doesn't rewrite, is
recorded as rewritten into the visible commit of its change below the
`merged_head_commit_id` of the group. If there isn't exactly one, it is recorded
as abandoned, with the `merged_head_commit_id` in place of its parents. If that
commit isn't visible here, the old one is a pin.

For every kind of ref, an old commit is not rewritten (§7.5.4.5) into a new
version of it, and what a bookmark of the remote has is a pin, by these rules,
with all refs as they are after the fetch:

1. A commit that a tracked bookmark of the remote has stays.
2. A commit stays if a local bookmark that is at or ahead of its tracked remote
   bookmark `B` has it, the new version isn't on `B`, and that either doesn't
   have `B` as an ancestor, or has commits as ancestors that neither `B` nor the
   local bookmark has, but a bookmark that didn't have the old commit.
3. A commit that an untracked bookmark or a proposal ref has stays, unless the new
   version is on the default bookmark.

Of several new versions left, those on the default bookmark win. The heads that
the proposal refs have after the fetch are pins in the passes before theirs.

For proposal refs, an abandoned commit without an abandoned or rewritten parent,
but with a rewritten descendant, gets the parents of the new version of the
nearest one in place of its own: it may have landed with another proposal.

A partial view (§5.6) removes no proposal ref: the commits that a
merge made of the proposal come with the bookmarks, and local work follows only
if both arrive together.

##### 7.5.4.2 Applying one kind

The repository view holds, per kind, local refs `local[name]` and remote refs
`remote[R][name] = {target, state}` with state `tracked` or `untracked`. An
absent remote ref has an absent target.

```text
apply(kind, R, server_refs, scope):
    # scope: requested names for partial bookmark views, otherwise every name
    changes = []
    for name in scope, over names in server_refs or in remote[R] of this kind:
        old = remote[R][name] or absent
        new = server_refs[name] or absent
        if old.target != new: changes += (name, old, new)
    if changes empty: return

    old_heads     = added IDs of every old.target in changes
    new_heads     = added IDs of every new in changes
    old_visible   = current visible heads of the repository
    imported      = commits among ancestors(new_heads) that weren't in the repository before
    add new_heads to the visible heads

    for (name, old, new) in changes:
        state = old.state if old is present else default_state(kind, R, name)
        if state == tracked:
            base = old.target if old.state == tracked else absent
            local[name] = merge_ref(local[name], base, new)          §7.5.4.3
            add the added IDs of local[name] to the visible heads
        remote[R][name] = {target: new, state}

    abandoned = []
    if git.abandon-unreachable-commits and old_heads non-empty:
        abandoned = abandon(old_heads)                              §7.5.4.4
    rewritten = {}
    if git.record-synthetic-predecessors and new_heads non-empty:
        rewritten = record_rewrites(kind, old_visible, old_heads, new_heads, imported)   §7.5.4.5
    abandoned -= rewritten                                          (reporting only)
```

`default_state` decides the state of a ref the client sees for the first
time:

* A bookmark is tracked if its name matches the string pattern
  `remotes.<R>.auto-track-bookmarks` (jj's glob syntax by default),
  otherwise untracked.
* A tag is always tracked.
* An existing remote ref keeps its state. Tracking is decided once, when
  the ref first appears.

Clone overrides this for the default bookmark (§7.4 step 5).

##### 7.5.4.3 Ref merge

`merge_ref(left, base, right)` merges three `RefTarget` term lists as jj's
`merge_ref_targets` does. `None` stands for an absent term. Commit
ancestry `is_ancestor(a, b)` includes `a == b`.

```text
merge_ref(left, base, right):
    # 1. trivial merge of the three targets as whole values
    if left == right:  return left
    if left == base:   return right
    if right == base:  return left

    # 2. flatten into one term list, negating the base
    m = left.terms ‖ invert(base.terms) ‖ right.terms
    invert([a0, r0, a1, r1, …, r(n−1), an]) = [a1, r0, a2, r1, …, an, r(n−1), a0]

    # 3. simplify: cancel each add against an equal remove
    i = 0
    while i < len(m):                         i walks adds (even positions)
        j = first odd position with m[j] == m[i]
        if j exists:
            swap m[i] and m[j+1]; delete m[j] and m[j+1]   (stay at i)
        else:
            i += 2

    # 4. trivial resolution of the simplified list
    count each value: +1 per add position, −1 per remove position
    drop values whose count is 0
    if one value is left:               return [that value]
    if two are left:                    return [the one with positive count]

    # 5. ancestry-based reduction
    loop:
        find the first pair of adds (p, q), p before q, both non-None, with
            m[p] == m[q], or one an ancestor of the other
          and let x be the ancestor (p if equal) at add slot k
          and a first remove slot r whose value is None or an ancestor of m[x]
        if none: return m
        swap_remove(m, 2k), then swap_remove(m, 2r + 1)
            swap_remove(v, i) removes v[i] and moves the last element into
            position i; the second call sees the result of the first
```

A result with more than one term is a conflicted ref. This is how both sides
moving a bookmark produces a conflict, while a fast-forward on either side
resolves.

##### 7.5.4.4 Abandoning unreachable commits

This runs after the refs of the pass are updated.

```text
abandon(old_heads):
    pins = added IDs of every local bookmark and local tag
         ∪ (added IDs of every untracked remote bookmark and tag, all remotes)
             ∩ ancestors(visible heads)
         ∪ {root}
    result = (ancestors(old_heads) − ancestors(pins)) ∩ ancestors(visible heads)
    record each commit in result as abandoned
```

Tracked remote refs don't pin. Their targets were merged into the local
refs, which do. The working-copy commit doesn't pin either. If it sits on an
abandoned commit, it is rebased onto that commit's parents in §7.5.4.6.

##### 7.5.4.5 Recording rewrites

Commits are matched by change ID. Lists of commits come in jj's revset
order, newest index position first.

```text
record_rewrites(kind, old_visible, old_heads, new_heads, imported):
    old_by_change = change_id → commits in ancestors(old_heads) − ancestors(new_heads)
    new_by_change = change_id → commits in ancestors(new_heads) − ancestors(old_visible)
    rewritable    = (ancestors(old_heads) − ancestors(new_heads)) ∩ ancestors(old_visible)
    rewritten = {}
    for (change, new_ids) in new_by_change:
        old_ids = old_by_change[change] or []
        if kind == bookmark:                      # tags skip predecessors
            for n in new_ids ∩ imported:
                set predecessors(n) = [old_ids[0]] if old_ids else []
        if git.abandon-unreachable-commits:
            sources = old_ids ∩ rewritable
            if len(new_ids) == 1: record each source as rewritten into new_ids[0]
            else:                 record each source as divergently rewritten into new_ids
            rewritten += sources
    return rewritten
```

For tags the reference client records rewrites only. jj-lib doesn't let
other crates set predecessors, so tag imports leave `jj evolog` unlinked.

##### 7.5.4.6 Rebasing descendants

When the transaction commits, jj rewrites the rest of the repository:

| Record | Descendants | Local refs at the old commit | Working copy at the old commit |
| --- | --- | --- | --- |
| abandoned | rebased onto the old commit's parents | moved to the parents or deleted, per jj's settings | new commit on the parents |
| rewritten into N | rebased onto N | moved to N | moved to N |
| divergently rewritten into N₁…Nₖ | left alone | conflicted between N₁…Nₖ | moved to N₁ |

A rewrite record replaces an abandon record for the same commit. This is how
a teammate's amend moves local work onto the new version.

#### 7.5.5 After a restore of the server

If the server lost operations that the repository knows (§5.5.1), the old remote refs
are no base for a merge: the local bookmarks would go back with the server, and their
commits would be abandoned. So, before step 4 of §7.5.4.1, in the same transaction:

1. Get the refs after operation `last` with `GET …/view?op=last` (§5.5). A caller who
   may not read them goes on without.
2. Set every remote bookmark and remote tag, also those that weren't requested, to its
   target there, or to absent if it has none, or if its commit isn't here. Their state
   stays, also that of a tracked bookmark whose target is absent now. No local ref, no
   commit and no visible head changes.
3. Do the same with the tracked proposal refs. One that `last` doesn't have is no longer
   tracked, as another proposal can have its number by now.
4. If that moved any ref, say that the server was restored, and that everything stays.

The answer then applies as usual. What nobody else changed is ahead of the server, and
the next push sends it again. A bookmark that others moved since is in conflict. Without
the refs of step 1, each bookmark that isn't an ancestor or descendant of the server's is in
conflict.

`jj undo` can bring the old refs back, and with them the same loss. So the repository keeps
the `op_seq` and the `restores` from before such a fetch, with a hash of all refs of the
remote then. While the remote has these refs, they are what the repository knows. They go
once the server has the same refs again.

### 7.6 Push

#### 7.6.1 Update selection

First, compare the `op_seq` and the `restores` of `GET …` (§5.3) with those that the
repository knows. If the server lost something (§5.5.1), fail, and ask for a fetch
(§7.5.5). By what the repository knows, that would seem to be pushed already.

Selection and classification mirror `jj git push`. The reference client
never pushes tags and never sets `force`.

| Flags | Selected bookmarks |
| --- | --- |
| none | bookmarks pointing into `remote_bookmarks(remote=<R>)..@` |
| `-b PATTERN` | bookmarks matching the jj string pattern (glob by default), including new ones and deletions |
| `-r REVSET` | bookmarks pointing into the revset |
| `-c REVSET` | a new bookmark on each revision, named by `templates.git_push_bookmark` (default `"push-" ++ change_id.short()`) |
| `--named NAME=REVSET` | a new bookmark `NAME` on the revision |
| `--tracked` | every tracked bookmark |
| `--all` | every local bookmark, including new ones |
| `--deleted` | tracked bookmarks deleted locally, alone or with `--tracked` or `--all` |

`--all`, `--tracked` and `--deleted` replace the other selectors. The others
combine. Each selected bookmark is then classified:

| Classification | Named (`-b`, `-c`, `--named`) | Bulk (`-r`, `--tracked`, `--all`, default) |
| --- | --- | --- |
| already matches the remote | skipped | skipped |
| local bookmark conflicted | error | warning, skipped |
| remote bookmark conflicted | error | warning, skipped |
| remote bookmark exists but untracked | error, hint `jj bookmark track NAME@R` | warning, skipped |
| new on the remote | pushed (with `-b`, only if no other remote tracks it) | pushed with `--all`, else warning |
| deleted locally | pushed | pushed with `--deleted`, else warning |
| update | pushed | pushed |

Before sending, the commits each update would publish are checked. They
need descriptions unless `--allow-empty-description`, an author and a committer with
name and email, may not match
`git.private-commits` unless `--allow-private`, and must pass §2.6.6.
Conflicted commits get a warning, and an error when they would land on the
project's default bookmark without `--allow-conflicts`. A failed check is
an error for named bookmarks and skips bulk ones with a warning.

Each update is:

```text
RefUpdate{ name, expected = last-seen remote-tracking target (unset if none),
           new_target = local target (unset for deletion), force = false }
```

Clients SHOULD refuse to push commits that fail §2.6.6.

#### 7.6.2 Computing what to send

```text
new_heads  = new targets of all updates
known      = added IDs of this remote's remote bookmarks and tags, present locally
candidates = ancestors(new_heads) − ancestors(known) − root
present    = has(known ∪ candidates)            in chunks of 50,000
if some known ∉ present:
    known      = known ∩ present
    candidates = recompute
missing    = candidates − ancestors(present ∪ reused pending commits)   parents first
```

A push with no new targets skips `has`.

#### 7.6.3 Planning and packing

* Plan `missing` with predecessor hints (§6.3).
* Encode each item with §3.8, using the item's suggested base.
* Split into packs of about 64 MiB, 256 MiB of payloads and 250,000 objects. Each
  pack ends right after a commit frame, so a commit that adds more makes a
  larger pack, of at most `max_pack_size` bytes. A pack's size is
  `8 + frame bytes + 1 + len(varint(count)) + 32`. A single commit whose
  frames alone exceed the limit is an error naming the commit.
* Build each pack only when the one before is uploaded.

#### 7.6.4 Sending

```mermaid
flowchart TD
    A[first pack built] --> B{no other pack and size ≤ max_inline_pack_size?}
    B -- yes --> C[POST push with inline pack]
    B -- no --> D{any packs?}
    D -- no --> E[POST push, no pack]
    D -- yes --> F[GET view: each update's actual must equal expected or new target]
    F -- lease broken --> G[fail: fetch first]
    F -- ok --> H[POST packs?base=packs with delta bases]
    H --> I[record pending upload; append pack_id unless empty; build the next pack]
    I --> H
    H -- done --> J[POST push with packs list]
```

Deltas may cross pack boundaries: every upload names, as `?base=`, the reused
pending packs, and the earlier packs of this push that have the base of one of its
deltas. A URL has no room for the names of too many packs, so with more than 500
reused ones, an upload names none of them, and only makes deltas against the
earlier packs of this push.

A bare upload, for a scratch run or a new proposal, puts the head commit into a
pack of its own. When only the head is rewritten afterwards, the other packs can
still be reused (§7.6.6).

#### 7.6.5 Retries

| Error | Action |
| --- | --- |
| `413 too_large` | Refresh limits from `GET /api/shelter/v1/info`, persist them, rebuild packs, retry once. |
| `unknown_pack` or `missing_object`, with pending packs reused | Drop the reused entries, replan without them, retry once. |
| `503 uploads_busy` or `projects_busy`, for `fetch`, `has`, and a request that has or names packs | Send the request again after 1 s, then 2, 4, 8 and from there 10 s, up to 60 times. |
| `503 packs_checking` | Wait 2 s and send the request again, without a limit. |
| anything else | Fail. |

#### 7.6.6 Pending uploads

The file is `.jj/repo/shelter/pending/<remote>.toml`.

```toml
[[uploads]]
packs = ["<pack id>"]
commits = ["<hex commit id>", …]
uploaded-at = 1767225600      # Unix seconds
```

* Each successful upload appends an entry.
* Entries older than 24 hours are ignored. Unparseable files are treated as
  empty.
* A push reuses an entry only if all its commits are in `missing`, since the
  server publishes every commit in a pack that a push names: an entry may have an
  earlier version of a commit that the user has replaced, say to remove a secret.
  The parents of its commits must be on the server or in another reused entry. The
  push lists the entry's packs in `PushRequest.packs` and treats its commits as
  present.
* An accepted push, or a proposal created with the packs, removes the entries it
  named.

#### 7.6.7 Results

* **Accepted.** Take `refs.lock` and load the repository again (§7.5.4.1), but
  don't snapshot the working copy yet: what was edited during the push must not
  amend the published commit, which only becomes immutable with this step. Set
  each `name@remote` to the new target, tracked, or remove it for deletions. If
  the repository has seen the `op_seq` of the response or a later one, leave a ref
  that is neither at its old nor at its new target: a fetch has moved it on. Create
  the bookmarks of `-c` and `--named`, export the remote's Git refs, commit the
  jj transaction, and record the `op_seq` and the `restores` of the response, unless the
  repository knows a later operation, or one that the server lost.
* **Rejected.** Report each `STALE` result as
  "bookmark X moved on the server (to A) since it was last fetched (at B);
  run `shl fetch` first". Report `INVALID` results with the server's
  message.
* A retried push whose first response was lost is accepted with `UNCHANGED`
  results and recorded like any accepted push. So that a retry sends the same
  commits, commits signed for a push (`git.sign-on-push`) are committed to the
  repository before it.

---

## 8. Consistency model

| Operation | Guarantee |
| --- | --- |
| Fetch | Reads one operation and serves objects consistent with its view. |
| Push | Atomic and linearizable per project. |
| Upload | Invisible until a push publishes it. |
| `has`, objects | Published state only. |
| Compaction, prune | New operation, same view, different pack list. Fetch results are unchanged. |
| Edit | Linearizable with pushes. Same view and pack list. |
| Move | Linearizable with pushes. No write is accepted at the old path after the response. Requests in flight may fail with `project_not_found`. |
| Delete | Scheduled, and cancellable until it is due (§5.14, §5.15). When it runs, it is linearizable with pushes and cancellations, and requests in flight may fail with `project_not_found`. |

---

## 9. Constants

| Constant | Value |
| --- | --- |
| API root | `/api/shelter` |
| API prefix | `/api/shelter/v1` |
| Protocol version | 1 |
| Project path segments | 2 |
| Project segment length | 1–100 |
| Subproject slug length | 1–32 |
| Ref name length | 1–255 bytes, each component ≤ 250 |
| Pack magic, version | `SHPK`, 1 |
| Pack header, trailer | 8 bytes, 32 bytes |
| Empty pack | 42 bytes |
| Max varint length | 10 |
| Delta window log | ≤ 27 |
| Encoder raw threshold | < 64 bytes |
| Encoder small-delta comparison | ≤ 4096 bytes |
| zstd level (reference) | 3 |
| `max_pack_size` default | 1 GiB |
| `max_inline_pack_size` default | 8 MiB |
| `max_pack_decoded_size` default | 16 GiB |
| `max_pack_objects` default | 1,000,000 |
| Commits of an uploaded pack | ≤ 256 MiB |
| Delta and base together, uploads | ≤ 2^27 bytes |
| Push body limit | inline + 8 MiB, 200,000 entries |
| Ref updates, packs of a push | ≤ 10,000, ≤ 4,096 |
| Bookmarks and tags of a project | ≤ 50,000 |
| Unpublished uploads of a user, default | 128 GiB |
| Uploads and pushes of a user at once | 2 |
| Fetch and `has` body limit | 8 MiB, 200,000 entries |
| Server object size limit | file 512 MiB, tree 32 MiB, commit 4 MiB, symlink 1 MiB |
| Client object size limit | 1 GiB |
| Nested folders that a push may add | ≤ 512 |
| Path that a push may add | ≤ 4096 bytes |
| Parents of a commit that a push may add | ≤ 1000 |
| Conflict sides of a commit that a push may add | ≤ 1000 |
| Push attempts on lost race | 5 |
| Move-source tree reads per commit | 4096 |
| Hint commits | 10,000 |
| `has` IDs per request | ≤ 50,000 (server enforces) |
| Abort record message | ≤ 1 MiB |
| Fetch resume retries without a new commit | 6, after 1 to 30 s |
| Client pack target | 64 MiB, 256 MiB of payloads, 250,000 objects |
| Clone cache limit default | 256 MiB |
| Clone snapshot grace | 600 s |
| Pending upload reuse window | 24 h |
| Delay of a project deletion (reference) | 7 days |
| Project list limit | default 100, max 1000 |
| Ops limit | default 20, max 1000 |

---

## 10. Design rationale

These are the reasons behind choices a reimplementation might be tempted to
change.

| Choice | Reason | Cost |
| --- | --- | --- |
| Git object bodies as payloads | IDs reproduce byte for byte, so plain Git history and signed commits transfer intact. | SHA-1 only; SHA-256 Git repositories need a new format. |
| Closure invariant | One commit ID stands for its whole history, so `haves` can be a few dozen ref targets and fetch needs no negotiation rounds. | The server must verify every push (§5.11.6). |
| Parent-relative planning | Planning cost follows changed paths × tree depth, not history size, and every delta base is known to be on the receiver. | Reverts and copies re-send content the receiver has elsewhere. |
| Hints by change ID | jj rewrites constantly. Rewording a pushed commit costs one commit object in each direction instead of its changed subtree. | One extra index (change ID → commits) on each side. |
| One zstd frame per object | Stored frames are copied verbatim into fetch responses, so a server compresses once at push time and reads cost about as much as a file copy. | About 25 bytes per frame, and no cross-object compression. |
| Deltas only against suggested bases | Nobody can make the server compute deltas by crafting `haves`. | A delta whose base the client lacks is sent as a full frame. |
| Opaque pack IDs | The server is free to re-frame, deduplicate and index uploads. | Clients can't predict IDs and must remember them (§7.6.6). |
| Insert-once operation log | Pushes are linearizable with one insert of `(project, seq)` per push, which a database unique key or an object store's create-if-absent provides, with no lock service. | Every push writes a full view. |
| Content-addressed clone snapshots | Repeat clones of one ref state cost one lookup and a copy of stored bytes, so clone cost follows how often a project changes, not how often it is cloned. | Storage for one snapshot per ref state. |

### 10.1 Worked example

Alice pushed `main = C1`. Bob cloned it and pushes `C2` on top.

```text
Bob:   POST has [C1, C2]                    → [true, false]
       plan C2 against C1: big.txt (delta vs C1's big.txt), tree / (delta vs C1's /),
                           commit C2 (delta vs C1)
       POST push {pack: 3 frames, main: C1 → C2}
                                            → accepted, op 2
Alice still has main@origin = C1 and has moved local main to C3 on C1:
       POST has [C1, C3]                    → [true, false]
       POST push {pack: C3's objects, main: C1 → C3}
                                            → rejected: main STALE, actual C2
       POST fetch {haves: [C1, C3]}         → view {main = C2}, pack {big.txt Δ, /, C2 Δ}
       apply: main@origin = C2; main = merge_ref(C3, C1, C2) = [C3, C1, C2], a conflict
       Alice rebases C3 onto C2 as C3' and sets main = C3'
       POST has [C2, C3']                   → [true, false]
       POST push {pack: C3', main: C2 → C3'}
                                            → accepted, op 3
```

## 11. Roadmap

Roughly in order of importance:

1. **Finer authorization** on the protocol endpoints: token scopes,
   per-project read permissions, and protected bookmarks beyond the default
   bookmark. Every request already needs an API token (§7.2), and creates,
   edits, deletes and default bookmark pushes check the caller's role.
2. **Tag push** in the CLI. The protocol and server already accept tag
   updates.
3. **Partial and lazy clones** using `GET …/objects/{kind}/{id}`, since
   jj's backend API is async and designed for lazily fetched objects.
4. **Web UI and read APIs**, in progress in this repository: project pages,
   and reads of files, commits, diffs and conflicts through jj-lib on the
   server. Change IDs let them show a change's evolution across pushes.
5. **Operation-log sync** (optional): sharing jj operations for
   multi-machine or team workflows, negotiated as a capability.
