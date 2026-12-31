# Server storage design

`shelter-server` keeps its records in SQLite (`<data>/shelter.db`) and the
bytes of every project, its pack files and clone snapshots, as Treat Assets in
a directory (`<data>/assets`) or an S3 bucket. This document describes how
a project is stored and served. The record formats are defined in
[`storage.proto`](../crates/shelter-proto/proto/shelter/v1/storage.proto).
Implementation: [`storage.rs`](../src/server/storage.rs),
[`cache_storage.rs`](../src/server/cache_storage.rs),
[`project.rs`](../src/server/project.rs),
[`ingest.rs`](../src/server/ingest.rs),
[`pack_file.rs`](../src/server/pack_file.rs) and
[`prune.rs`](../src/server/prune.rs).

## Records

```text
shelter_store        the store ID, and shelter_store_owner whose the store is, see below
shelter_restored     the backup that this database is from, and whether an admin has looked since
shelter_restores     (project_id, nth): each time that the database went back, with the last operation it had then
shelter_projects     project_id → path, ProjectConfig
shelter_operations   (project_id, seq) → StoredOperation, inserted once
shelter_pins         (project_id, commit_id): the commits pinned for proposal history
shelter_packs        the pack files of a project, and when each may be released
shelter_hidden_refs  (project_id, name): commits kept for a while that no view shows
shelter_hidden_packs the packs of each hidden ref
shelter_clones       cached full-clone responses and the view each one answers
shelter_large_clones full clones that are too large to cache
shelter_archives     (project_id, archive_id): the source archives of releases
shelter_site_nars    (project_id, nar_id): the hosted sites with the size and the index of each, and the apps
shelter_app_backups  (project_id, asset_id): the encrypted backups of the data of apps
shelter_database_backups  the backups of this database, and shelter_backup_state whether they work
shelter_kept_packs   (project_id, pack_id): packs that only these backups still need
shelter_secrets_key  a value that only the right secrets.key opens
Assets               pack files, clone snapshots, release archives, and hosted sites, one namespace
                     per project
```

* Storage is keyed by the project's 16-byte random `project_id`, not by its
  path, so a move changes one row and a delete removes the project's rows in
  one transaction.
* A subproject (`owner/name+slug`, such as a wiki) is a project of its own.
  Only its path names the parent. Creating one requires the parent in the same
  statement, and a move or a delete of the parent includes its subprojects in
  the same transaction, so no subproject is ever left without its parent.
* The rows of the SeaORM `projects` table follow each of these changes, also
  when the client has gone away. A project whose row can't be written is
  deleted again. After a stop in between, the next start repairs the rows.
* A hosted site is one uncompressed NAR. Its index says where each file is, so a request reads a byte
  range of the NAR, and nothing is unpacked. The NAR has a reference of its own (`SITES`), so a cleanup
  of the binary cache never removes it. The tables `site_environments` and `site_deployments` say which
  NAR is online at which address.
* An app is there in place of a site, as the zstd-compressed tar of its package and all that this needs. Ten
  deployments of an app hold ten such files. While an app runs, its files and what it writes are in
  `playpen/apps/` in the data directory, which a start of the server empties.
* `ProjectConfig` holds the storage version (2), the object format, the
  default bookmark and description, the creation time and the `project_id`
  reported in `ProjectInfo`.
* Each project has its own asset namespace, the hex of its `project_id`.
* Listing projects reads `shelter_projects` in path order and never loads a
  project.
* The SeaORM `projects` table mirrors these records for
  the web UI; see the [README](../README.md#storage) and
  [agent-docs/database-schemas.md](../agent-docs/database-schemas.md).

**Upgrades.** Every server process sharing a data directory (serving
processes, and `prune`, `unpin` or `token` runs from cron) must run the same
version: stop them all, upgrade, start again. The storage version is not bumped
for every new field, and an older binary decodes newer operations without the
fields it doesn't know (for example `View.proposals`), so its next write would
drop them for good. There is no rolling upgrade.

## The store ID

The server deletes stored files that its database doesn't list, so the wrong
database next to them would cost all of them. To prevent that, the database,
the asset store (`assets/store-id`, or the object `store-id` in the bucket)
and the data directory (`store-id`) keep the same random ID. The first start of
a new installation writes it. The server doesn't start, and deletes nothing, if

* the store or the data directory has another ID than the database, or files but
  no ID;
* the store is empty, though the database lists files.

The folder `app-data/`, with the data of apps, has the ID once more, as it can have
a file system of its own. If the ID is missing there, the server starts, but no app
that stores data does: that file system may not be mounted.

The usual cause is a wrong `--data` or bucket, a missing `--s3-bucket`, or a
`shelter.db` that is gone. Correct the option, or get the database back with
[`shelter-server restore`](operations.md#after-a-loss). If the database is the right one, for example after you
moved the files, tie the files to it with the options of the server, then start again:

```sh
shelter-server adopt-store --data /path/to/data
```

A day later, the server deletes every stored file that this database doesn't list.
Files in `app-data/` stay for 7 days. Until then, you can still find that another database
is the right one, and give the files to that.

**The owner.** A copy of a database has the same ID. So the store and the database also share a second random
value, in `store-owner` and in `shelter_store_owner`. Each `restore` and each `adopt-store` makes a new one. The
server compares them when it starts, every minute, and before it deletes or writes a backup of the database. If
they differ, another server took the store over, and this one closes its port and ends. Only right after such a look does
it delete the files that nothing needs, and not on the first day after a `restore` or an `adopt-store`.

Both commands may take the operations of projects back. So each adds a row for each project to `shelter_restores`, with
a random ID and the last operation. Clients [compare them](protocol/specification.md#551-restores) with what they know,
and keep what the server lost.

## Backups of the database

The server puts [backups of `shelter.db`](operations.md#backups-of-the-database) into the store, beside the assets:

```text
database/parts/<name>/00000, 00001, …   a tar, compressed with zstd, encrypted, and cut into parts of 16 MiB
database/index/<name>                   written last: which key opens it, and the encrypted rest
name = <number>-<random>
```

* A copy is made with `VACUUM INTO`. So it is of one moment, no writer waits for its end, and no deleted row is in it.
  But the search index can keep the old text of an issue or proposal that was edited or deleted, until the next search,
  and some of its words for longer: in a backup as in `shelter.db`.
* Without its index, a backup doesn't count, and its parts are deleted before the next one is made.
* The key of each backup is encrypted for the store ID and its name. So nobody without `secrets.key` can change one, or
  pass an old one off as new.
* The table `shelter_database_backups` follows the store. A backup keeps its row, and with it the packs that it names,
  until its files are gone. A store that isn't there, such as a disk that isn't mounted, has lost no backup.
* A server doesn't start with a `shelter.db` that is older than the newest backup, such as a copy that someone put back:
  it would delete the packs that came later. `restore` gets the newest one. If the older one is right after all,
  `adopt-store` says so, and the server goes on with a higher number.

`shelter-server restore --apply` unpacks one beside the place of the database, and changes this copy before it goes there:

* It gets a new owner, and notes which backup it is from. For a day after that, nothing is deleted that was in the store.
* The entries of all files that are gone are removed: clone snapshots, NARs, sites, release archives, uploads. One listing
  of the store tells which these are. With an entry left, the asset store would drop the same bytes when they come again.
  A project whose pack is gone keeps the ID of the pack, so whoever still has it can upload it.
* Sessions, unfinished sign-ins and debug tokens are deleted, and access tokens move to `shelter_paused_tokens`.
* Runners are paused, and their jobs go back to the queue. `ci_restored_runners` has them until someone resumes or pauses
  them: until then, pushes queue builds that wait for them. Effects end that waited or ran.
* `shelter_restored.held` is 1 until an admin has looked. While it is, no scheduled effect or lock update runs, no lock
  update merges, and no project and no backup of deleted app data is deleted.
* Apps whose disk is still in `app-data/` have no last deployment, so whichever starts first waits for a backup of it.

Before the store gets the new owner, the command looks whether every place can be written. The directories `jj/`,
`debug-snapshots/`, `repro-nars/` and `runner-uploads/` are emptied if they are there. They name their files by the numbers
of operations and jobs, which others get now.

**The data of apps.** Each backup of it has the name of the disk that it is a copy of, and the row of an app has the
backup that its disk was made from. Whoever restores or deletes the data gives the app another disk. So an app gets the
last backup of its own disk back, or what this was made from, and nothing that someone replaced or deleted.

## The operation log

The state of a project is the **operation with the highest sequence
number**. Each `StoredOperation` holds:

* `view`: all bookmarks, tags and proposal refs after the operation;
* `packs`: the full list of live packs;
* `changes` and `added_packs`: what changed relative to the previous
  operation (for the audit log and for incremental reloads);
* `added_pins` and `removed_pins`: the commits the operation pins for
  proposal history (§5.11.6a of the
  [specification](protocol/specification.md)) or for a release, or unpins (`shelter-server
  unpin`);
* `default_bookmark`: the project's trunk at that moment, when the operation
  changes a bookmark. The push was checked against it, so sandbox CI takes only
  a move of this bookmark for a trunk move, whatever is trunk later;
* `timestamp_millis`, `description`, `client`.

**Pins** are stored as deltas, not copied into every operation: the
transaction that inserts an operation applies its `added_pins` and
`removed_pins` to `shelter_pins`, which therefore always holds the pin set as
of the latest operation. Loading a project reads the latest operation and
`shelter_pins` in one read transaction; refreshing applies the deltas of each
newer operation to the in-memory set; prune and the push path read that set.
An operation pins only commits that are not pinned yet, and only when a ref
stops reaching them (a deletion or a move that is not a fast-forward), so a
fast-forward pins nothing.

**Committing** a push means inserting `(project_id, seq + 1)`. Exactly one
writer can create a given sequence number. A writer that loses the race
reloads the new operation, re-validates its push against it, and tries
again. The same transaction marks the packs the operation lists as
published and applies its pin deltas. For a push or a merge that changes
bookmarks of a wiki, it also checks that the bookmarks that releases pin are
still the ones the change was checked against, and otherwise the writer starts
over as well.

**Refreshing.** When a newer operation only adds packs, the server loads the
indexes of the added packs into its in-memory state. When the new
operation's pack list drops packs, as after compaction or `prune`, it
rebuilds that project's object index and commit graph from the new pack
list.

**Crash safety**: pack files are stored before the operation that publishes
them. A crash at any point leaves either the old state, or the old state plus
unpublished pack files, which are released later.

## Pack files

An uploaded pack is validated and re-framed into a **stored pack**
([ingest.rs](../src/server/ingest.rs)):

* every object gets one **full frame**, raw or zstd and never a delta.
  Frames uploaded that way are kept byte for byte. Objects uploaded as
  deltas are decompressed (which validation requires anyway) and
  zstd-compressed once, here;
* the uploaded **delta frame is kept next to the full frame** if it is
  smaller, so fetches can forward it verbatim;
* objects the project already has are dropped;
* the pack ID is the SHA-256 of the whole pack file (below), so uploads are
  idempotent and retries are free.

Uploads that name earlier packs with `?base=` decode their deltas against
those packs' objects. The stored pack still has a full frame for every
object, so no stored pack depends on another.

Each pack's `PackIndex` lists, for every object, the location of its full
frame and optional delta frame, plus **every commit, decoded** into the
internal model of
[`objects.proto`](../crates/shelter-proto/proto/shelter/v1/objects.proto).
The index and the pack are stored together as one **pack file**, one Asset
whose ID is the pack ID, with the index first:

```text
file   = prefix index pack
prefix = "SHSP" version:u8 memory:u24le index_len:u64le    16 bytes, version = 1
index  = PackIndex (protobuf)                               index_len bytes
pack   = the stored pack (protocol/specification.md §3)
```

`memory` is how much memory the server needs for the index, by the estimate of
[`--max-index-mib`](operations.md#limits-of-a-push): the low 19 bits, shifted left by
the number in the upper five.

Frame offsets in the index are relative to the start of `pack`. Naming the
file by the SHA-256 of all its bytes means the asset store needs no table
from pack IDs to its own IDs, and a pack can never exist without its index.

Loading a project reads only the indexes, never the pack data. Each index
costs two ranged reads: one of the 16 bytes that tell how much memory it takes, and
one of the index, once there is room for it. The server builds:

* an in-memory **object index**, `(kind, id) → (pack, offset, length, …)`;
* an in-memory **commit graph** with generation numbers and change IDs, used
  for fetch negotiation, predecessor hints and `has`.

Reading one object is one ranged read and at most one decompression. There
are never delta chains to follow. Packs of 32 MiB or less are cached whole,
and adjacent frames are read together, so serving a fetch from S3 costs a
handful of requests rather than one per object.

### Compress once, copy on read

Shelter's own packs are compressed at **push** time. On the **read** paths of the
protocol the server only copies bytes:

| Request | Server work |
| --- | --- |
| fetch / clone | plan, then concatenate stored frames: the pusher's delta if the client has its base, the full frame otherwise |
| repeated full clone | stream one cached snapshot (see [Clone cache](#clone-cache)) |
| `GET …/objects/…` | one ranged read, sent as stored with `Content-Encoding: zstd` (or decompressed once for clients without zstd) |

Read cost therefore depends on bytes served, not on history depth or how
much delta work a request could trigger. The server never computes a delta for
them, and nobody can make it do so by crafting `haves`.

**Git clients** are the exception. Their packs have another format, so the server
decodes each object, computes deltas against the versions in parent commits, and
compresses with zlib at 130–165 MiB/s per thread. At most half of the cores do that
at once, a few MiB for each client in turn, on threads of their own. The
[clone cache](#clone-cache) saves full clones that work, but not shallow ones, or
fetches of one branch.

The price is storage. Every version of every object is kept compressed in
full, where a delta-only store would keep most versions as small deltas.
Storage cost is linear and predictable. CPU spent on reads under crawler or
CI load is neither.

### Clone cache

A full clone (no `haves`, no filters) of an unchanged project always has
the same answer, so it is built once and stored as a **content-addressed
snapshot** Asset, recorded in `shelter_clones` with the view it answers.
Shelter fetches and Git clones (`git-upload-pack`) keep separate snapshots.

A full-clone `POST …/fetch` answers `303 See Other` to
`…/clones/{snapshot hash}`. That is a plain `GET` of an immutable,
content-addressed URL that the client may cache forever. It is `private`,
because only the project knows who may read it. Without an account, which works
for public projects only, a shared cache may keep it for a minute. The
server's work per repeat clone drops to one lookup and a copy of stored bytes.

* The snapshot is keyed by the view's refs, so compaction doesn't
  invalidate it.
* All clients that want the same clone share one build. It goes to a temporary
  file first, and ends five minutes after the last of them left. While the refs
  change fast, each state has a build of its own, and an older one never replaces a
  newer one.
* At most 8 builds run at once on the server, which bounds their memory and disk.
  Past that, clones are streamed.
* Git clients wait as long as the build takes, and get an empty packet every 5
  seconds meanwhile. Clones by `shl` cost little to stream, as they only copy
  frames, so they are streamed after 15 seconds.
* A build that fails is logged, and the clone is streamed.
* A streamed clone takes one of the 16 places of its user. Waiting for a build and
  getting a stored snapshot take none.
* A clone over `--clone-cache-mib` is remembered until a prune, or until it has
  fewer commits because refs went away, and then streamed at once. A higher limit
  makes the server try again.
* When the refs change, the old snapshot is retired and kept for a 10-minute
  grace period so that clients redirected just before a push can still
  download it.
* Responses larger than `--clone-cache-mib` (default 256) are streamed
  without caching.

The cost of serving clones is therefore bounded by how often the project
**changes**, not by how often it is cloned.

## Compaction

Every push adds a pack. Left alone, a busy project accumulates thousands
of small packs, which means thousands of index reads on a cold start. The
server compacts automatically. After a push, if a project has more than
`--compact-min-packs` packs (default 32), a background task merges the
smallest ones (each under 64 MiB, up to 512 MiB in total, and a quarter of `--max-index-mib`) into one pack by
copying frames verbatim, full and delta. No decompression is needed. It then
commits an operation with the new pack list and an unchanged view through
the same insert-once log, so compaction is safe alongside concurrent pushes.
Pushes only wait for that last step, not for the copy.

## Hidden refs

A scratch CI run needs a commit that no bookmark has. The server keeps it
under a *hidden ref* until the run expires after 7 days, or is deleted:

* The packs of the commit stay uploads: no operation lists them, so views,
  clones, revsets, `has` and Git never see their objects. A push that has the
  same objects stores them again. The packs of one hidden ref, with what is
  published, are the whole history of its commit.
* The indexes of its packs are loaded when something of the commit is read, and take
  room like a project ([operations.md](operations.md#limits-of-a-push)). They leave
  when another needs it and nobody reads them.
* `POST …/fetch` sends the commit when its ID is in `wants`, to the owner of
  the run and to the project's maintainers. To anyone else it is
  `unknown_commit`.
* A hidden ref is checked against the latest operation and stored only while
  that is still the latest, so a prune can't remove what it needs in between.

## Prune

`shelter-server prune <project-path>` (or `cargo run -- prune
<project-path>`, which needs no Treat runtime) removes pushed content that no
ref and no pin reaches any more, such as a secret pushed by mistake and then
force-pushed away. It:

1. reads the current operation and plans every commit reachable from its
   bookmarks, tags, proposal refs, the project's pinned commits and its
   hidden refs;
2. writes one new pack with those objects: their full frames, plus the
   stored delta frames whose base is also kept;
3. commits operation `seq + 1`: an unchanged view and pins,
   `packs = [new pack]`, description `prune`. On a lost race it starts over
   from the new operation, up to 5 times;
4. drops the project's clone snapshots;
5. reports how many commits, objects and bytes it removed.

The bytes of the replaced packs stay in the store for the
[backups of the database](#backups-of-the-database), out of reach, for up to 7 days.
`shelter-server backups delete` erases them at once.

If every object is reachable, prune writes nothing. `--dry-run` reports the
counts without writing anything. A running server rebuilds the project's
index when it sees the operation.

**Pinned commits.** The commit of a release is pinned, and so is a commit of
the wiki that a release shows as a fixed change, also after the release shows
another one. Proposal history is pinned forever: a force-push that replaces a
proposal head, or a non-fast-forward move of an open proposal's source or
target bookmark, pins the old head, and prune keeps it. A secret that reached
such a ref is therefore not removed by prune alone. Unpin it
first, then prune:

```sh
shelter-server unpin --project alice/project <commit-id>...
shelter-server prune alice/project
```

`unpin` takes full hex commit IDs, fails without changing anything if one of
them isn't pinned, and commits an operation whose `removed_pins` are those
commits. Unpinning a commit that is an ancestor of another pin, or of a ref,
does not remove it: unpin every pin and move every ref that reaches it.
Proposal revisions, reviews and threads that refer to a pruned commit can no
longer show its contents.

**Caches.** Clone snapshots, object URLs, and raw files at a commit are served
as immutable, so clients that fetched them may keep them. For users they are
`private`. Those of a public project that someone fetched without an account
are `public` with `s-maxage=60`, and so are its pages: a CDN in front can still
serve them for up to a minute after a prune. Purge it to be sure.

**Visitors.** People without an account can't read a commit any more as soon as
no bookmark, tag, proposal, or published release of the public project has it
in its history, before any prune. Users can, by its ID, until the prune.

**Clients.** Clients that fetched the pruned commits keep them. A client
whose remote-tracking refs pointed at pruned commits recovers on its own:
its next push drops known targets the server no longer has (see
§7.6.2 of the [specification](protocol/specification.md)).

## Releasing storage

Nothing needs a `gc` command. Each minute the server releases:

| What | Released after | Measured from |
| --- | --- | --- |
| Uploads that no operation published (rejected, abandoned or pending pushes) | 24 hours | the last upload; covers the CLI's pending-pack reuse |
| Uploaded packs with a commit that a push refused because a folder is nested too deep, a path is too long, or it has too many parents or conflict sides | at once | no push can publish them |
| Packs the latest operation stopped listing (compaction, prune) | 10 minutes | the operation that dropped them; covers reads that started earlier. Their bytes stay out of reach until the last [backup of the database](#backups-of-the-database) from before is gone, for up to 7 days |
| Hidden refs | at once | their expiry; the packs that only they held go with the uploads above |
| Clone snapshots replaced by a newer view | 10 minutes | the replacement |

Then it deletes the bytes of each Asset without a reference whose last upload is more
than an hour old: right after it looked that it still [owns the store](#the-store-id),
and not on the day after a restore.
Operations are tiny and never released: they form the project's audit log
until the project is deleted.

## Memory model

| Component | Size | Bounded by |
| --- | --- | --- |
| Object index | ~250 bytes per object | active projects only (listing projects loads none) |
| Commit graph | ~700 bytes + twice its text per commit | active projects only; with the object index, `--max-index-mib` per project, and one and a half times that for all |
| Payloads, trees, whole small packs, and answers of reads | shared | `--cache-mib` (default 512) |
| A pack that is uploaded, up to 16 at once, 4 on fewer than 8 cores | up to 0.4 GiB, usually far less | 16 to 128 MiB of decoded delta bases, a sixteenth of the memory for all, and a delta of 128 MiB with its base |
| The new objects and commits of an upload or a push | as in a project | `--max-index-mib` for each, and for all over 32 MiB together; a quarter of it for all others |
| A clone or a fetch | up to 6 MiB, and ~150 bytes per object sent | per client, 16 for each user |
| The same for Git | up to 60 MiB, and ~300 bytes per object sent | the same 16 |
| A clone snapshot that is being built | the same | 8 on the server |
| Text of searched wikis | about twice their Markdown files, shared | 128 MiB ([operations.md](operations.md#wiki-search)) |

A project is loaded on first use and **unloaded after 10 minutes without
requests** (`--project-idle-secs`). Server memory therefore scales with the
working set of active projects plus a fixed cache budget, not with the
number of hosted projects. A project with a million objects, 100,000 of them
commits, needs roughly 300–400 MB while it is loaded.

Large uploads and the packs made of them, and new clone snapshots, are in
temporary files in the data directory, which have no names and go away with their
request. Files over 8 MiB are checked and sent piece by piece.

## jj repository cache

Reads for Shelter's own features go through jj-lib (see
[agent-docs/project-reads.md](../agent-docs/project-reads.md)). Each project
read that way gets a jj repository in `<data>/jj/<project id>/`: jj's
operation store and commit index over a backend that reads the project's
packs. Objects jj writes while it merges or rebases stay in a bounded
in-memory scratch store. Only a merge on the server publishes them, the ones
that its result needs, in a pack of its own. The directory is a cache:
deleting it loses nothing, and the next read rebuilds it, also when it is
damaged. Deleting a project removes it.
