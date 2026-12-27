# Architecture

Shelter is a hosting service built for Jujutsu (jj). This document explains
how the pieces fit together and why they are shaped the way they are.

```text
 ┌──────────── developer machine ─────────────┐           ┌────────────── server ───────────────┐
 │                                            │           │                                     │
 │  jj (stock, optional)   shl (jj-cli +      │  HTTP     │   shelter-server (Treat app)        │
 │        │                Shelter commands)  │ protobuf  │   ├─ protocol: fetch negotiation,   │
 │        ▼                     ▼             │ + packs   │   │  pack ingest, atomic push (CAS),│
 │  ┌──────────────── jj-lib 0.44 ────────┐   │ ◀───────▶ │   │  compaction, clone cache        │
 │  │ .jj/repo  op log · view · index     │   │           │   ├─ read-only Git Smart HTTP       │
 │  │ store/git (Git backend; Shelter     │   │           │   ├─ web UI and RPCs                │
 │  │     bookmarks as refs/remotes/*)    │   │           │   └─ reads through jj-lib           │
 │  └─────────────────────────────────────┘   │           │              │                      │
 └────────────────────────────────────────────┘           │   SQLite records · Treat Assets     │
                                                          │   (directory or S3) · jj cache      │
                                                          └─────────────────────────────────────┘
       shared crate: shelter-proto (wire types · Git object encoding and decoding · pack format · planner)
```

## Crates

| Crate | Depends on jj? | Role |
| --- | --- | --- |
| [`shelter-proto`](../crates/shelter-proto) | no | Protobuf messages (generated with `prost` + `protox`, no `protoc` needed), Git object hashing, decoding and encoding, the pack format and codecs, ref helpers, and the **object planner** both sides share. |
| `shelter-server` ([`src/`](../src)) | jj-lib 0.44, for reads and merges | The Treat application: the protocol endpoints, read-only Git Smart HTTP, the web UI, SQLite records and Treat Assets, the in-memory index and commit graph, ingest, fetch, push, and the `prune` and `token` (API tokens) commands. |
| [`shelter-cli`](../crates/shelter-cli) | jj-cli and jj-lib 0.44 | The `shl` binary: all of jj plus `init`, `clone`, `fetch`, `push`, `remote`, `project`, `server` and `auth`. Raw Git object I/O, pack building, and the Git-ref bridge to jj-lib's ref import and export. |

The **protocol path of the server does not use jj**. Push, fetch and
verification decode Git objects with `shelter-proto`, which derives jj
metadata the way jj's Git backend does, so the protocol never depends on
jj-lib's changing API. The server links jj-lib to **read** projects for
Shelter's own features (files, commits, diffs, conflicts, revsets), and to
**merge** proposals: a custom jj backend over the stored objects and a
per-project jj repository cache, see
[agent-docs/project-reads.md](../agent-docs/project-reads.md). What a merge
writes is published like a push. The server and the CLI share one jj-lib
version and upgrade together.

## Key decisions

### Not the Git protocol

jj can already push to Git hosts. Those hosts understand neither change IDs
nor jj conflicts, and the Git protocol knows nothing about rewrites. Shelter
indexes change IDs on the server (to find earlier versions of rewritten
commits), keeps conflicted commits and conflicted refs as ordinary data, and
applies fetched state with `jj git fetch` semantics. Plain Git clients still
get read-only access over Git Smart HTTP.

Locally, Shelter uses jj's **Git backend**, the only production backend in
jj. Repositories stay fully usable with the stock `jj` binary.

* `shl init` and `shl clone` follow jj's `git.colocate` setting.
* Shelter mirrors its remote-tracking bookmarks as Git refs
  `refs/remotes/<remote>/*` in the backing Git repository. In a
  non-colocated workspace, they are internal.
* Fetch writes these refs and runs jj-lib's own Git import, so it behaves
  like `jj git fetch`, evolog links included. Push and remote changes
  export the refs with jj-lib.
* Remote tags have no Git refs. Shelter applies them itself.

### Git object bodies on the wire

For the `git` object format every payload is the Git object body, copied
from the sender's object database and written unchanged into the
receiver's. jj metadata (change ID, conflict terms and labels) is derived
from the commit headers jj writes, exactly as jj's Git backend reads them.

* Every commit jj can store reproduces its ID on every receiver, including
  plain Git history, signed commits, and commits from other jj versions.
* Every party verifies every ID by hashing, commits included.
* Payloads don't mirror jj-lib's internal types, so a jj type change is not a
  protocol change.

A sender refuses commits whose jj metadata lives only outside the Git object.
See §2.6.6 of the [specification](protocol/specification.md).

### One planner, three uses

The rule for "which objects does the receiver need, and what can each be
delta-compressed against" is implemented once, in `shelter_proto::walk`. It
builds push packs (client), streams fetch responses (server), and verifies
that pushed history is complete (server). Delta bases for files and trees
come from the same path in a parent commit or in an earlier version of the
same change, and a commit's delta base is its first parent. All of these
are guaranteed to be on the receiving side, which makes zstd `--patch-from`
style deltas safe without extra negotiation. See §6.1 of the
[specification](protocol/specification.md).

### Server state as an insert-once operation log

Each push inserts a new, self-contained operation `(project_id, seq + 1)`
into SQLite. Exactly one writer can create a given sequence number, which
makes pushes atomic and linearizable; the loser reloads, re-validates and
retries. The same transaction records which packs the operation lists.
Project edits and moves are operations too, and a move or delete is one
transaction, which includes the project's subprojects, because storage is
keyed by `project_id`, not by path.
Everything else is immutable, content-addressed pack data kept as Treat
Assets, which the server releases once no operation needs it. See
[storage.md](storage.md).

### Requests have an API token, except reads of public projects

The protocol and the read-only Git Smart HTTP routes need an API token:
`Authorization: Bearer` from `shl`, or the HTTP Basic password from `git`.
Only what reads a public project works without one, within
[limits of its own](operations.md#crawlers-ci-and-heavy-read-traffic). Tokens are `treat-auth` API tokens, issued by the web UI, the
CLI's device sign-in, or `shelter-server token`. Authorization is by role:
any user reads and pushes ordinary bookmarks and tags, creates need the
caller's own owner segment, edits and deletes a maintainer, and direct pushes
to the default bookmark, or to a bookmark of a wiki that a release pins,
follow the project's Trunk rules (admin push, verified SSH signatures, no
conflicts), checked inside the push's write lock, with the roles of that moment,
against the commits that land. See §7.2 and §5.11.6b of the
[specification](protocol/specification.md) and
[authentication.md](../agent-docs/authentication.md).

### Built on jj-cli

`shl` registers its commands with jj-cli's `CliRunner`. Config loading
(including repo-level config), snapshotting, stale working copies, revsets,
templates, signing and `jj undo` are jj's own code. Push selection and safety
checks reuse jj-lib's classification and follow `jj git push`. See
[cli.md](cli.md).

### Mirroring jj's own remote semantics

The client applies a fetched view with jj-lib's own Git import, the code
`jj git fetch` uses for Git remotes.

* Remote-tracking bookmarks keep their tracking state.
* Tracked bookmarks are three-way merged into local bookmarks.
* Unreachable commits are abandoned.
* Remote rewrites count as rewrites, with evolog links, so local descendants
  follow a commit that a teammate amended.

`trunk()`, `auto-track-bookmarks` and `immutable_heads()` carry over
unchanged.

## Request flow: push

```text
shl push
 ├─ jj-cli: load workspace and config, snapshot the working copy
 ├─ GET …/{owner}/{name}: still the same project, and its default bookmark
 ├─ select bookmarks (jj git push rules); classify
 ├─ check descriptions, authors, private commits, conflicts; sign-on-push in a
 │  transaction of its own; reproducibility
 ├─ revsets: ancestors(new) ~ ancestors(known)          → candidates
 ├─ POST …/has (known ∪ candidates)                      → missing commits
 ├─ Planner(GitObjects) with predecessor hints           → object list
 ├─ small: build one pack                                → POST …/push {pack, ref CAS updates}
 │  large: GET …/view lease check; build a pack of ~64 MiB,
 │         POST …/packs?base=…, and so on                → POST …/push {packs, ref CAS updates}
 │     server: authenticate the token (401 otherwise);
 │             decode, hash every object, dedupe;
 │             store a full frame per object (+ the uploaded delta);
 │             evaluate updates, verify closure (Planner(ProjectSource)),
 │             apply the rules of the default and pinned bookmarks
 │             (403 trunk_push_forbidden / 409 bookmark_pinned,
 │             unsigned_commits or trunk_rule),
 │             insert operation (project, seq+1), update the in-memory index
 │             → maybe compact in the background
 └─ refs.lock; load the repository again; jj transaction: set name@origin,
    export refs/remotes/origin/*; commit the operation
```

## Request flow: fetch

```text
shl fetch
 ├─ jj-cli: snapshot; haves = targets of all refs in the view
 ├─ POST …/fetch
 │     server: wants = view targets; paint walk with generation numbers
 │             send header{view}; plan and stream commit by commit
 │             by copying stored frames (full clones cached)
 ├─ PackDecoder: write each object raw into the Git odb, verify its ID;
 │  resume with extra haves after a dropped connection
 ├─ refs.lock; load the repository again; ask again if it has seen a newer
 │  operation of the server than the answer shows
 ├─ write refs/remotes/origin/* from the view
 └─ jj transaction: jj-lib import of origin's bookmarks (name@origin,
                    merges, abandon unreachable, rewrites, evolog);
                    tags by hand; rebase descendants; update the working copy
```
