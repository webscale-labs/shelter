# Proposals & Merge Groups (Design)

Status: implemented, but for group titles. [Backend Implementation Plan](#backend-implementation-plan) (milestones P0–P7) says how the backend (server, protocol, schema, and the `shl pr` CLI) was built, and also amends this spec where the codebase requires it. This document defines Shelter's jujutsu-native **Proposals** (equivalent to pull requests), supporting both regular bookmarks and anonymous proposal-owned refs, **Tier 2 Merge Groups** (stacked landing via cut points), server-side auto-rebase, the `shl proposal` (`shl pr`) CLI flow, SeaORM schema changes, and the web UI.

> [!NOTE]
> Section 5 (**Web UI & UX**) and the review tables in Section 3 are reconciled against the Shelter Figma `Toddframes` page (`Proposals page` `306:9074` and `Proposal page` `306:9284`, screens 1–16).

## Core Decisions

| Topic | Decision |
| --- | --- |
| Source ref | Proposals support both **named bookmarks** (`v2-rewrite → trunk`) and **anonymous proposal-owned refs** (`pr-42 → trunk`) stored in a hidden server namespace. |
| Stacking model | **One Proposal, multiple Merge Groups** using lightweight **cut points** (no heavy sub-PRs). A proposal with no cut points is 1 implicit unnamed group with zero extra UI chrome. |
| Graph scope | **Tier 2 (choke-point cut points):** cut points are allowed at any commit in `to_bookmark..head` that cleanly partitions the DAG (every commit is before or after the cut, with no merge-from-trunk bypassing it). Non-linear diamonds stay grouped as one indivisible unit while linear segments around them remain splittable. Schema uses `boundary_change_id` so Tier 3 (parallel DAG merge groups) stays an additive upgrade later. |
| Stack direction | **Oldest-at-top** (`trunk()` / merged groups at the top, next-to-merge below, remaining groups downward to proposal head), consistent across Proposal creation, Conversation, Changes, Evolution, and Conflict views. |
| Who edits cut points | Both the **proposal author** and **project maintainers** (admins/maintainers). |
| Partial merge & rebase | Server **auto-rebases** remaining unmerged groups onto the updated `to_bookmark` in the same atomic VCS operation via `jj-lib`. |
| Approvals after auto-rebase | **Preserved** when the server auto-rebase is conflict-free (remapped to the new commit IDs). Sandbox check results are not reused on a different boundary commit. Pushing a revision queues a check of its exact tip; with `trunk_merge_checks_pass` the checks gate blocks until such a run of the exact candidate passed. |
| Review features (Figma parity) | Includes **inline diff comments** anchored to `(change_id, file_path, line)` (carried across rewrites and ported as `Addressed in rev N` in Evolution), **per-file `Viewed` checkboxes**, and **per-change `Mark change reviewed`** progress tracking. |
| Signing on server merges | Shelter signs a commit it rewrites with its own key when every commit it replaces counted as signed (`src/server/server_signing.rs`). The signature gate needs every change to carry an SSH signature by a key registered to an active Shelter user or, with `trunk_merge_server_signed` (the default), one by the server that counts (see the signature gate below). |
| CLI ergonomics | Single smart create-or-update command (`shl proposal` / `shl pr`), with locally tracked anonymous proposals visible in the user's own `jj log` as `pr-42@origin` (invisible to other users unless they opt in). |

---

## 1. VCS Protocol & Hidden Proposal Refs

Extend `shelter.v1` ([crates/shelter-proto/proto/shelter/v1/api.proto](../crates/shelter-proto/proto/shelter/v1/api.proto)) with a third ref namespace dedicated to anonymous proposals, separate from `bookmarks` and `tags`:

- **Naming:** `pr-<scoped_id>` (e.g. `pr-42`). The CLI mirrors bookmarks and proposals into one Git ref directory (`refs/remotes/<remote>/`), so both exact collisions (bookmark `pr-42`) and path-prefix collisions (bookmark `pr-42/x`) are prevented by reserving those names for bookmarks ([G2](#amendments-from-the-codebase)).
- **`View`:** add `repeated Ref proposals = 4;` (sorted by name, same `RefTarget` merge representation).
- **`FetchRequest`:** add `repeated string proposals = 6;`.
  - When empty (default `shl fetch` / `shl clone`): server returns **no** proposal refs in `View.proposals`. Other contributors' repos and `jj log` never see anonymous proposals.
  - When non-empty: server returns the matching entries in `View.proposals` and includes their commits in the fetch pack. Omission of a previously tracked name signals that the proposal was merged/closed and its ref deleted, so `shl` untracks it locally.
- **`PushRequest` / `RefUpdateResult` / `RefChange`:** support proposal ref updates alongside `bookmarks` and `tags` (e.g. `repeated RefUpdate proposals = 8;` and a `RefKind` enum replacing `bool is_tag`).
  - Protocol `push` only allows CAS-updating **existing** open anonymous proposal refs for authorized callers (author or maintainer). Creating a new anonymous proposal ref happens atomically through the Forge REST API (`POST /api/v1/projects/{owner}/{name}/proposals`).
- **GC (`src/server/prune.rs`):** treat `view.proposals` and the project's pinned commits (`Project::pinned_commits`, proposal history, see [G4](#amendments-from-the-codebase)) as GC roots alongside `bookmarks` and `tags`. `shelter-server unpin` releases pins (e.g. a pushed secret) so a later prune can remove them.
- **`jj-lib` cache (`src/server/repo/jj_repo.rs`):** add `view.proposals` targets to the mirrored jj view's **heads** so revsets, diffs, conflicts, and shortest prefixes see all proposal commits, while keeping them out of `Snapshot::refs().bookmarks` (exposed separately if needed).

---

## 2. CLI Flow (`shl proposal` / `shl pr`)

`shl pr` is an alias for `shl proposal`.

```text
shl pr [-r REVSET | -b BOOKMARK] [--to BOOKMARK]
       [-t TITLE] [-m BODY] [--draft] [--cut REVSET]...
       [--depends-on REF]... [--related REF]...
       [--new] [--dry-run] [--web]
shl pr <NUMBER> [-r REVSET] [--dry-run]
shl pr list [--mine | --state open|draft|merged|closed]
shl pr view [NUMBER] [--web]
shl pr fetch <NUMBER>
shl pr checkout <NUMBER> [--group N]
shl pr untrack <NUMBER>
```

`--depends-on` and `--related` link the proposal to others ([linked-proposals.md](linked-proposals.md)), also when it is updated. `REF` is `owner/name#N`, or `'#N'` (quoted, since a shell reads `#` as a comment) in the same project. `shl pr view` lists the links.

### Smart create-or-update resolution (`shl pr`)
Target revision defaults to `@` if non-empty, else `@-` (overridden by `-r REVSET`). When `-b BOOKMARK` is given, it opens a bookmark-backed proposal. Otherwise:

The stack base is the target bookmark (`--to`, else the project's default bookmark) as last fetched from the remote, `<to>@<remote>`, not `trunk()`.

1. **Rewritten tracked proposal:** If a tracked `pr-<N>@<remote>`'s Change ID has a visible local commit that is the target revision, update proposal `#N` to the target; else, if it has one among the target's descendants (the target is inside the proposal, e.g. after amending a lower change), update `#N` to that commit (its new head).
2. **Extended tracked proposal:** Walking ancestors from target toward the base hits a tracked `pr-<N>@<remote>` → update proposal `#N` (extending its head).
3. **Squashed head:** A tracked `pr-<N>@<remote>` shares another change with the stack, and its own Change ID has no visible commit any more (e.g. squashed into the change below) → update proposal `#N` to the target. `--new` skips rules 1 to 3.
4. **Fresh stack:** No tracked proposal found → create a new anonymous proposal.
5. **Ambiguous:** A rule finding several tracked proposals, or one of rule 3 whose own change still exists beside the stack, refuses and names them so the user passes `shl pr <NUMBER>` or `shl pr --new`.

*Title/body when `-t` is omitted (Open Question 2, decided): the title is the first line of the oldest change's description (an empty one is an error asking for `-t`), the body the rest of the description of a single-change stack, else empty. No `$EDITOR` template.*

### Local tracking & sync
- A locally tracked anonymous proposal is the remote-only ref `pr-42@origin` in jj's view, mirrored as a Git ref. Nothing else records it, so `jj undo` can't leave a second record behind.
- They appear in the tracking user's `jj log`, work in stock `jj` revsets (`jj diff --from pr-42@origin`), and keep fetched commits reachable from jj's GC.
- When Shelter auto-rebases remaining groups after a partial merge, the author's next `shl fetch` pulls both `main@origin` and the rebased `pr-42@origin`; jj's Change ID rewrite tracking automatically rebases `@` and local descendants onto the server-rebased stack with evolog links intact.
- When `#42` finishes merging or closes, the server deletes `pr-42` from `View.proposals`, and the next `shl fetch` automatically untracks and removes `pr-42@origin`. The commits of a closed proposal stay in the repository.

### Wire flows
- **Create anonymous proposal:**
  1. CLI runs `shl push` safety checks (empty description, `git.private-commits`, `git.sign-on-push`, conflict warning).
  2. CLI negotiates via `POST /api/shelter/v1/.../has` and uploads packs via `POST /api/shelter/v1/.../packs`.
  3. CLI calls `POST /api/v1/projects/{owner}/{name}/proposals` with `{ title, body, to_bookmark, draft, cuts, source: { anonymous: { head_commit_id, packs } } }`.
  4. Server ingests/verifies packs, allocates `work_items.scoped_id` (`#N`) and inserts `work_items`, `proposals`, and `proposal_merge_groups` in one DB transaction, then publishes one `StoredOperation` creating `proposals["pr-N"]`. The operation-log indexer records revision 1 (`proposal_revisions`). The DB and the operation log cannot share a transaction ([G5](#amendments-from-the-codebase)).
- **Update anonymous proposal:**
  - Standard CAS push via `POST /api/shelter/v1/.../push` updating `proposals["pr-N"]` (reusing lease checks, pending-pack resume, and `--dry-run`).
  - The operation-log indexer (not a push hook, so bookmark-backed proposals moved by a plain `shl push` are covered too) records a `proposal_revisions` row and reconciles any broken cut points.
- **From an edit on the web** (`proposals/file_edit.rs`; today only the wiki's editor):
  - The server writes and signs one commit for the user, then opens an anonymous proposal with it, or puts it on top of an open proposal of the user, whose source is `pr-N` or a bookmark. The rows and the publish are those of the CLI's ways above, under one `indexer::lock`.
  - The commit is a new change above the last cut point, so it joins the last merge group, and no approval covers it.
  - A repeated request finds the change of the first one and gives the same answer. The other rules are in [embedded-subprojects.md](embedded-subprojects.md#editing-on-the-web).

---

## 3. SeaORM Database Schema

Follows all conventions in [database-schemas.md](database-schemas.md): `#[sea_orm::model]` under `src/server/entities/`, Jetify TypeID newtypes in `src/server/typeid.rs`, and `DeriveActiveEnum` (`String`) in `src/server/enums.rs`.

### New TypeID prefixes
- `proposal_merge_group` (`ProposalMergeGroupId`)
- `proposal_revision` (`ProposalRevisionId`)
- `proposal_event` (`ProposalEventId`)
- `proposal_diff_thread` (`ProposalDiffThreadId`)
- `proposal_diff_comment` (`ProposalDiffCommentId`)

### New enums (`src/server/enums.rs`)
- `ProposalSourceKind`: `bookmark | anonymous`
- `ProposalGroupState`: `open | draft | merged`
- `ProposalMergeStrategy`: `rebase | squash`
- `ProposalRevisionTrigger`: `opened | pushed | group_merged`
- `ProposalEventKind`: `cut_added | cut_moved | cut_removed | cut_reconciled | group_updated | group_merged | state_changed | link_added | link_removed`
- `DiffSide`: `old | new`

### Entity changes

| Table | Key Columns | Constraints / Foreign Keys | Purpose |
| --- | --- | --- | --- |
| `proposals` *(recreated)* | `id`, `work_item_id`, `author_id`, `name`, `body`, `state`, `source_kind`, `source_ref`, `to_bookmark`, `last_op_seq: Option<i64>`, `pending_merge: Option<Json>`, `merged_at`, `closed_at`, `created_at`, `updated_at` | Replaces `from_bookmark` with `source_kind` + `source_ref`; the table is dropped and recreated (decision D3). `last_op_seq` records the operation that merged or closed the proposal; history is read by pinned commit ID, not `at_op`. `pending_merge` is the intent of a server merge in flight ([G5](#amendments-from-the-codebase)). | Core proposal entity |
| `projects` *(updated)* | Existing columns + `proposals_op_seq: i64` (default 0) | — | Cursor of the proposal operation-log indexer |
| `proposal_merge_groups` *(new)* | `id`, `proposal_id`, `title: Option<String>`, `state`, `boundary_change_id: Option<String>`, `merge_order: Option<i32>`, `merge_strategy`, `merged_by_id`, `merged_op_seq`, `merged_base_commit_id`, `merged_head_commit_id`, `merged_change_ids: Option<Json>`, `merged_at`, `created_at`, `updated_at` | `FK proposal_id -> proposals.id` (`Cascade`), `FK merged_by_id -> users.id` (`SetNull`), `INDEX(proposal_id)`. Every proposal has one unmerged tail row (`boundary_change_id = None`) plus one row per cut point and one frozen row per merged group. | Cut-point definitions & frozen landed group history |
| `proposal_landed_commits` *(new)* | Composite PK `(commit_id, group_id)`, `landed_commit_id: String` | `FK group_id -> proposal_merge_groups.id` (`Cascade`), `INDEX(group_id)` | What a merge replaced each commit with: what landed, or its rebased version in the rest |
| `proposal_reviews` *(recreated)* | Existing columns + `op_seq: i64`, `target_group_id: Option<ProposalMergeGroupId>` | `FK target_group_id -> proposal_merge_groups.id` (`SetNull`). Dropped and recreated with `proposals` (decision D3). | Review header & interdiff anchor |
| `proposal_review_commits` *(new)* | Composite PK `(review_id, change_id, commit_id)` | `FK review_id -> proposal_reviews.id` (`Cascade`). | Exact `(change_id, commit_id)` snapshot reviewed |
| `proposal_approvals` *(new)* | Composite PK `(proposal_id, change_id, commit_id, user_id)` | `FK proposal_id -> proposals.id`, `FK user_id -> users.id` (both `Cascade`), `INDEX(user_id)` | What each user approves now, which the gates read. A verdict replaces the user's rows of its changes |
| `proposal_diff_threads` *(new)* | `id`, `proposal_id`, `change_id`, `file_path`, `side` (`DiffSide`), `line: i32`, `original_commit_id`, `original_revision_version: i32`, `resolved_at`, `resolved_by_id`, `created_at` | `FK proposal_id -> proposals.id` (`Cascade`), `FK resolved_by_id -> users.id` (`SetNull`), `INDEX(proposal_id)`, `INDEX(proposal_id, change_id)`. | Inline diff comment thread anchored to the Change ID that last touched the line so comments follow rewrites & port in Evolution |
| `proposal_diff_comments` *(new)* | `id`, `thread_id`, `author_id`, `review_id: Option<ProposalReviewId>`, `is_pending: bool`, `body`, `created_at`, `updated_at` | `FK thread_id -> proposal_diff_threads.id` (`Cascade`), `FK author_id -> users.id` (`Cascade`), `FK review_id -> proposal_reviews.id` (`SetNull`), `INDEX(thread_id)`. | Replies inside an inline diff thread (supports pending comments submitted via the Review popover) |
| `proposal_file_views` *(new)* | Composite PK `(proposal_id, user_id, file_path)`, `commit_id: String`, `viewed_at` | `FK proposal_id -> proposals.id` (`Cascade`), `FK user_id -> users.id` (`Cascade`). | Per-file `Viewed` checkbox state in Files & Changes tabs (invalidated when `commit_id` changes for that file) |
| `proposal_change_reviews` *(new)* | Composite PK `(proposal_id, user_id, change_id)`, `commit_id: String`, `reviewed_at` | `FK proposal_id -> proposals.id` (`Cascade`), `FK user_id -> users.id` (`Cascade`). | Per-change `Mark change reviewed` progress (`2 of 4 reviewed`) in Changes tab & Review popover |
| `proposal_revisions` *(new)* | `id`, `proposal_id`, `version: i32`, `op_seq: i64`, `head_commit_id`, `base_commit_id`, `trigger`, `actor_id`, `created_at` | `UNIQUE(proposal_id, version)`, `FK proposal_id -> proposals.id` (`Cascade`), `FK actor_id -> users.id` (`SetNull`). | Evolution matrix & interdiffs via `at_op` |
| `proposal_events` *(new)* | `id`, `proposal_id`, `actor_id`, `kind`, `payload: Option<Json>`, `created_at` | `FK proposal_id -> proposals.id` (`Cascade`), `FK actor_id -> users.id` (`SetNull`), `INDEX(proposal_id)`. | Activity timeline interleaved with `thread_comments` |

---

## 4. Server Stack Engine & Merge Pipeline

### Tier 2 choke-point computation (read path)
Given the current `Snapshot` (merged and closed proposals read their pinned commit IDs, which stay indexed as hidden commits):

1. Resolve `base = to_bookmark` and `head = source_ref`; evaluate `P = base..head` inside `repo::job::run`.
2. A commit `X ∈ P` (`X ≠ head`) is a **valid Tier 2 choke point** iff:
   - Every commit in `P` is in `(::X) ∪ (X::)` (no parallel branch beside `X`), **and**
   - No commit in `P \ (::X)` has a parent outside `X::` (no merge-from-`trunk` bypassing `X`).
3. Sort active DB cut points (`boundary_change_id = Some(cid)`) by their topological order in `P` (`base → head`) to partition `P` into ordered unmerged groups `G_1, …, G_k` (with the tail row taking whatever remains up to `head`).
4. **Reconciliation on push:** If a push squashes/abandons a boundary Change ID or moves it inside a non-linear fork, walk its ancestor(s) in the previous revision's stack (`base_commit_id..head_commit_id`) to snap to the nearest surviving valid choke point (or drop the boundary if empty) and log a `cut_reconciled` event. As implemented, a boundary that became the stack's head (its group lost every change above it) also snaps to the choke point below it rather than being dropped, so `[a, b | c]` with `c` abandoned becomes `[a | b]` (a deliberate, tested reading; `stack.rs`).
5. **Approval evaluation per group `G_i`:** User `U` approves `G_i` iff for every `(change_id, commit_id)` in `G_i`, `U`'s latest non-comment review covering `change_id` has `state == Approved` and matching `commit_id`. A divergent change needs all of its commits approved. Moving a cut point can shrink an approved group without losing approval, and growing a group never sneaks unreviewed changes past the gate: a verdict names the head it is about, and one on a group also its commits (`scope.commit_ids`), so it is `409 stale_state` when the group has others by then. Approvals of banned users don't count. Anyone signed in may approve, but only approvals by project maintainers (`projects::can_maintain`: a server admin, the owner, or an accepted `admin`/`maintainer` collaborator) count toward `approvals_required`; the author's never do. The gate reports both (`approvals.count` counted, `approvals.total` all, author excluded), and `approved_by` lists every approver.
6. **Merge gates per group `G_i`:** Evaluated against `projects.trunk_merge_*` of the project, or of its parent for a subproject (`projects::merge_rules`) (`approvals_required`, `checks_pass`, `no_conflicts` via `Snapshot::conflicted_commits`, `changes_signed`, and `is_next` / not blocked by a `Draft` group above it). The checks gate is evaluated from the recorded run of each group's tip commit: `passed` satisfies it, `failed`/`pending`/`missing` block, and `missing` means no run covered this exact candidate (the trunk moved or nothing ran yet). A server without sandbox CI reports `not_configured` and does not block. A group can be a `Draft` of its own (`service::set_group_draft`); its titles cannot be set yet. A draft follows its changes: when a cut is added, moved, or removed, or a push breaks it, whatever group takes changes of a draft group is a draft until someone marks it ready (`rows::carried_drafts`), and a group whose draft changes have all left is open again, unless it got new or rewritten ones. When a push drops a change of a draft, groups with a rewritten change below it become drafts, as it may have been squashed into them.
   - **Signature gate:** with `trunk_merge_changes_signed`, every commit of `G_i` needs a **verified** signature: an SSH signature (`gpgsig` header armored `-----BEGIN SSH SIGNATURE-----`, sshsig namespace `git`, as jj's `ssh` backend and `git -c gpg.format=ssh` write it) that verifies over the commit and whose key is in `signing_keys` for a user without treat-auth's ban mark (`signing::KeyRing`, loaded once per request; `Stack::verify_signatures` sets each `StackCommit.signature`). With `trunk_merge_server_signed`, a signature by an unrevoked key of the server counts too, while everyone whose work the commit is still does (`server_signing::settle`): those who signed the commits it replaced have that key registered and are not banned, and those the server wrote it for exist and are not banned. `server_signatures` records them, by user ID, when a merge or the server writes the commit, and rewriting it again carries them along. The records of every project count, and all of them must hold; a commit without any is unverified, which is what deleting the project with its only record leaves. `check_trunk` and the views use the same function. OpenPGP/X.509, malformed, other-namespace, and unregistered-key signatures count as unverified; the committer's email plays no part. `SignatureGate.unverified_change_ids` lists the failing changes, and each `ProposalCommit` carries `signed`, `verified` (whether the project accepts the signature), `verified_signer` (the signer's username), and `server_signature` (for whom the server signed it, and who had signed the originals; no names when only another project has a record).
   - Where only users' own signatures count, the gate is also closed (`signatures.needs_rebase`) while a merge would rewrite the changes, as they don't sit on the target: the author rebases and pushes them.
   - **Dependency gate:** when the proposal depends on others ([linked-proposals.md](linked-proposals.md)), all its groups are blocked until each of those has merged as a whole. `dependencies.unmerged` lists the ones that have not, with their state.
   - **Complexity gate:** when a merge has to rebase the stack (it doesn't sit on the target) and the parents of one of its merges are too complex to merge ([project-reads.md](project-reads.md)), no group is mergeable. `complexity.complex_change_ids` lists those changes. A merge or rebase that only turns out too large while it runs (file sizes, lines) is `422 too_complex`, also in a preview, and lands nothing. The server remembers a refused rebase for that target and head (`Caches.refused_rebases`), so nobody has to wait for it again. That closes no gate, because a squash doesn't merge the versions in between and may still work. The merge dialog previews before it lets anyone merge.

### Merge + auto-rebase execution (write path)

```mermaid
flowchart LR
  A["Pre-flight checks\n(role, gates, non-conflicted trunk)"] --> B["jj-lib job in scratch Session\n1. Land G1 (rebase or squash)\n2. Abort 409 if trunk conflicts\n3. Auto-rebase G2..Gk onto new trunk"]
  B --> C["Pack scratch objects\n& ingest_pack"]
  C --> D["Atomic CAS op (push path)\nUpdate to_bookmark +\nUpdate/delete source_ref"]
  D --> E["SeaORM tx\nFreeze G1, remap clean approvals,\nrecord revision/event"]
```

1. **Pre-flight at `op_seq = S`:** Verify caller meets `project.trunk_merge_role`, re-check all `trunk_merge_*` gates for `G_1` (or consecutive ready groups `G_1..G_m`), and confirm `to_bookmark` is not conflicted.
2. **Rewrite in `jj-lib` (`repo::job::run` with `ShelterBackend` scratch `Session`):**
   - **What landed before is no part of the stack** (`stack::landed`): a commit that a merge landed under another commit ID (`proposal_landed_commits`, also for a squash), as long as the target has that one, and everything before it landed too. A merge of a part of a proposal records what the rest was rebased to as well, and `landed` follows up to `MAX_REWRITES` (100) records from one commit to the next. So a proposal stacked on a merged one, and one from a protected source bookmark that stayed where it was, has only its own changes, as after a fast-forward: in its page, gates, plan, previews, and merge. When nothing else is left, the stack is its head alone, for a merge to record that (also when another proposal landed the same commits as they are, `stack::load_landed`), and a new proposal is `empty_proposal`. Merges from before this table have no records; there only the rule of the next point applies.
   - **Land `G_1` onto `to_bookmark`:**
     - `Rebase`: rebase `base..group_tip` onto `to_bookmark`.
     - A change that `to_bookmark` has already with the same content is left out, as `jj rebase` does: a rebased copy of it landed, or was pushed. The result names the commit that the target has. A squash leaves it out together with what it builds on. When nothing else is in the group, the target stays, and the merge has an operation without a change.
     - `Squash`: 3-way merge `group_tip` onto `to_bookmark` into one commit with the chosen message.
     - If `project.trunk_merge_no_conflicts` is true and landing introduces any conflict, abort with `409 merge_conflict` (returning the conflicted paths).
   - **Auto-rebase remaining suffix (`group_tip..head`):**
     - Rebase children of `group_tip` onto `new_trunk`.
     - Always succeeds even if conflicts arise (jj writes conflicted commits cleanly while preserving Change IDs); record which rebased commits stayed conflict-free.
3. **Publish atomically:** Pack all new objects from the scratch `Session` with `shelter_proto::pack`, ingest via `ingest_pack`, and apply one atomic CAS operation under `project.write_lock`:
   - `bookmarks[to_bookmark]`: `old_trunk → new_trunk`
   - Remaining groups exist: `proposals[source_ref]` (or `bookmarks[source_ref]`): `old_head → new_head`
   - Final group landed: delete `proposals[source_ref]` for `Anonymous` proposals (optional checkbox for `Bookmark` proposals).
   - Retry on `STALE` race (or return `409 stale_state`).
4. **Update SeaORM:**
   - Freeze `G_1` as `Merged` (`merge_order`, `merge_strategy`, `merged_op_seq`, `merged_base_commit_id`, `merged_head_commit_id`, `merged_change_ids`, `merged_by_id`, `merged_at`), with a `proposal_landed_commits` row for each commit that landed as another one, and for each that the rebase of the rest replaced. When the target has all of the rest already, its groups freeze too, and the proposal is merged.
   - **Preserve approvals on conflict-free auto-rebase:** for every remaining commit `(change_id, old_commit_id → new_commit_id)` that rebased with zero conflicts, remap matching `proposal_approvals` and `proposal_review_commits` rows from `old_commit_id` to `new_commit_id`.
   - Insert `proposal_revisions` (`GroupMerged`) and `proposal_events` (`group_merged`).
   - If final group, set `proposals.state = Merged`, `last_op_seq = Some(new_op_seq)`, `merged_at = Some(now)`.

---

## 5. Web UI & UX *(reconciled with Figma `Toddframes`)*

Routes: `/{owner}/{name}/proposals`, `/{owner}/{name}/proposals/new?bookmark=<name>`, and `/{owner}/{name}/proposals/{scoped_id}`.

These pages also show the proposals of the project's subprojects, such as its wiki, which share its numbers. Each of those has the tag of its subproject, and the list has the filter **All / Code / Wiki** when there is one. See [embedded-subprojects.md](embedded-subprojects.md#proposals).

The Checks tab shows the selected merge group's boundary commit and, when enabled, its latest
manual sandbox run and log. Reviewers are not assigned; the Reviewers card shows submitted reviews.

Figma reference (`Toddframes`, page `306:7310`):
- **Proposals page** (`306:9074`): `Proposals page` (`306:9077`), `Propose a bookmark` (`306:9196`).
- **Proposal page** (`306:9284`): single-group default screens 1–10 (`306:9287` Conversation, `306:9448` Files, `306:9786` Changes, `306:10002` Evolution, `306:10272` Checks, `306:10934` Review popover, `306:10472` Merged, `306:10628` Merge dialog, `306:10663` Conflict, `306:10773` Contributor view) and multi-group / anonymous `pr-41` prototype screens 11–16 (`412:3161` Merge groups Conversation, `413:3198` Changes, `413:3492` Files, `413:3896` Checks, `412:3389` Review popover, `412:3420` Partial merge dialog).

### Proposals List (`306:9077`)
- **Toolbar:** Segmented state filter (`Open`, `Draft`, `Merged`, `Closed`) + `Author ▾`, `Checks ▾`, `Sort: Recently updated ▾`, backed by the scoped header search bar (`author:`, `bookmark:`, `status:ready`).
  - In the app, `SectionNav` slides the state indicator while the requested list loads. Merge readiness, Author, and Sort use the same styled filter controls as Issues; picks preserve the other filters and reset pagination. With JavaScript disabled, they submit through a GET form.
- **Main list:** Each row displays `#scoped_id`, title, optional `Ready to merge` or `1/3 groups merged` progress pill (multi-group pill shown only when >1 group exists), source pill (`ssh-signing → trunk` for bookmarks or `pr-41 → trunk` for anonymous proposals), head change ID, change/group counts, author (`via shl pr` when anonymous), linked issue (`closes #N`), and right-aligned Checks + Review status (scoped to the next-to-merge group when stacked). Below open proposals sits a compact **Recently merged** list.
- **Right sidebar:**
  - **Propose from the CLI:** Copyable `$ shl pr` snippet for pushing and opening/updating an anonymous proposal directly from `jj`.
  - **Ready to propose:** Pushed bookmarks without an open proposal yet, each with a one-click `Propose` button leading to the web creation page.

### Propose a Bookmark (`306:9196`)
- Starts with the project's default target, but any other unconflicted pushed bookmark can be selected. The stack, suggested title and description, and conflict check update for the selected target; title and description edits are kept and merge-group cuts reset. The conflict check previews a rebase of the uncut stack without publishing objects.
- Shows the change stack oldest first, optional cut points at valid Tier 2 choke points, Title, Description, linked `Closes` issues, and controls to create a draft or open proposal.
- Right sidebar shows `$ shl push <bookmark>` (with a note that `shl pr` opens anonymous proposals directly without bookmarks) and `"Checks run on each merge group's tip"`.

### Proposal Detail (`306:9284`)
- **Header:** `← All proposals`, title + muted `#scoped_id`, state pill (`Open`, `Open · 1/3 groups merged`, `Draft`, `Merged`, `Closed`), source pill (`ssh-signing → trunk` or `pr-41 → trunk`), metadata (`proposed … by … · N changes · revision V · closes #N`), `Check out ▾` (`shl pr checkout N` / bookmark checkout), and `•••`.
- **5 Navigation Tabs:** **Conversation** · **Files N** · **Changes N** · **Evolution V** · **Checks ✓ P/T** (or `paused`).

#### 1. Conversation tab (`306:9287`, `412:3161`)
- **Left column:**
  - Opening description card (`Markdown` / `MarkdownEditor`).
  - **Stack / Merge Stack Card (oldest-at-top):**
    - *Single-group default (zero extra chrome):* header (`Merges N changes into trunk` · `based on trunk … · oldest first · no conflicts · ✂ Split stack`) and flat oldest-to-newest change rows (`change_id`, description, `changed in rev V` pill, `✓ signed`, `+A −D`).
    - *Multi-group view:* collapsed **`✓ Merged`** groups at the top (expandable/clickable to view frozen landed diff), **`Next to merge`** active group with its check/approval summary, hoverable `✂ Split here (valid choke point)` affordance between linear commits (absent inside non-linear diamonds), explicit `✂ Cut point after <change_id>` dividers with `Move · Remove` actions for authors/maintainers, and **`Draft`** groups below (excluded from merge until marked ready).
  - Interleaved timeline of review cards (`Changes requested`, `Approved`, `Approved Group N`), comments, and compact VCS/CI events (`merged Group 1 · remaining groups auto-rebased cleanly`, `Approvals preserved on Group 2 · Checks re-ran`, `pushed revision V · view interdiff`).
  - Bottom comment composer with `Comment` and **`Review ▾`** buttons.
- **Right sidebar:**
  - **Ready to merge** card (scoped to **`Ready to merge · Group N`** when >1 group exists): gate checklist (`Checks passing`, `Approved by … (preserved)`, `No conflicts with trunk`, `All changes signed`), primary **`Merge all changes individually`** / **`Merge Group N (K changes)`** button, secondary **`Squash into one change`** / **`Squash Group N into 1 change`** button (plus a `Merge Groups N–M` shortcut when consecutive groups are ready). On the **Contributor view** (`306:10773`), merge buttons are disabled with a lock explanation. On the **Merged** view (`306:10472`), replaced by a `Merged into trunk` summary card.
  - **Reviewers** card (with per-group status such as `Groups 1–2` when stacked).
  - **Closes** card (linked issues with upvote badge; stays open until final group merges).
  - **Linked proposals** card ([linked-proposals.md](linked-proposals.md#proposal-page)): `Depends on`, `Needed by`, then `Related`, with an add field and remove buttons for the author and maintainers.
  - **Bookmark / Source ref** card (`ssh-signing` for bookmarks; `pr-41` with `"Anonymous · auto-deleted on final merge · shl pr checkout 41"` for anonymous proposals).

#### 2. Files tab (`306:9448`, `413:3492`)
- **Group scope bar** *(shown only when >1 group exists)*: pills for `All unmerged`, `✓ Group 1 (merged)`, `Group 2 · Next to merge`, `Draft · Group 3`, plus a right-aligned `Review Group N ▾` trigger.
- **What it compares** (`src/server/proposals/ranges.rs`): what the commits change, from the merge base with the target to the head, like the scopes of the Changes tab, the file count and `proposals/{n}/progress`. The target moving on, a merge of it into the proposal, or what landed before under other commit IDs adds no files. The start is `fork_commit_id` of the detail (none with several merge bases, which merge as jj merges parents); `base_commit_id` stays the target as it is now, which merges and checks use. The merged groups together leave out what landed between them.
- **Left rail:** Filterable `FileTree` with `N viewed` counter, per-file checkmarks, `+A −D` stats, and unresolved inline comment count.
- **Right pane:** Combined diff header (`All changes combined` or active group summary, `Unified | Split` toggle, `Whitespace ▾`) followed by collapsible file diff cards showing `from <change_id>`, per-file **`Viewed`** checkbox (`proposal_file_views`), and **inline diff comments** (`proposal_diff_threads` / `proposal_diff_comments`) anchored to the change that last touched the line (`on <change_id> · line L`) with `Resolve` and inline reply composer.

#### 3. Changes tab (`306:9786`, `413:3198`)
- **Left stack rail (oldest-at-top):** Starts with `◆ <trunk_change_id> trunk() · base` at the top, followed by changes in oldest-to-newest order (and `J / K` keyboard navigation hint). When >1 group exists, adds an `"All unmerged changes"` shortcut, collapsed `✓ Merged` groups, `Next` / `Draft` group headers, `cut` boundary pills, and `✂ Cut point · Edit` dividers. Each change row shows `changed in rev V`, comment count, and `✓ reviewed` progress.
- **Right detail pane:** Selected change metadata (`change_id`, `commit`, group badge, `auto-rebased` / `changed in rev V`, signature badge), **`↑ Older`** / **`Newer ↓`** navigation buttons, full description, `Comment on change`, `View in Evolution`, **`Mark change reviewed`** (`proposal_change_reviews`), scope toggle (`This change only | Up to this change`, or `Whole Group N` when stacked), and file diffs with `Viewed` checkboxes.

#### 4. Evolution tab (`306:10002`)
- **Revision matrix (oldest-at-top rows):** Columns for each `proposal_revisions` entry (`Rev 1`, `Rev 2 [from]`, `Rev 3 [current] [to]`), showing each Change ID's commit prefix and transition pill (`new`, `rebased`, `rewritten`, `unchanged`, `merged`, `auto-rebased`), plus a bottom `Checks · reviews` summary row.
- **Interdiff section:** `Rev A ▾ → Rev B ▾` selectors (default `previous → latest`, quick shortcut `since my last review → latest`), `Hide rebase-only changes` checkbox, oldest-at-top per-change interdiffs, and ported inline review threads tagged **`Addressed in rev V`** when the commented line was rewritten.

#### 5. Checks tab (`306:10272`, `413:3896`)
- **Group boundary bar** *(shown only when >1 group exists)*: switches between each group's boundary commit (`✓ Group 1 (merged) · 8/8`, `✓ Group 2 (bvnqrplm) · 8/8`, `✕ Group 3 (zxcyvbnm) · 6/8`), noting that CI re-runs on each group boundary after auto-rebase.
- **Matrix & logs:** Nix flake check matrix across target systems (`x86_64-linux`, `aarch64-linux`, `aarch64-darwin`), `Re-run` button, expandable inline CubeSandbox microVM log viewer (`Raw log · Download`), right-hand `Sandbox` metadata card (runner, network egress, Nix cache hits, signing key), and `Earlier revisions` history below.

##### Running sandbox checks

Sandbox checks are opt-in on an x86-64 Linux Shelter server with access to `/dev/kvm` and
unprivileged user namespaces. The server embeds [Playpen](https://github.com/webscale-labs/playpen);
only Playpen's jailed VMM runs as a child process.

The work is split between two repositories:

| Part | Where |
| --- | --- |
| VMs, guest image and scripts, dependency fetches, dependency caches, step limits | Playpen's `crates/playpen-nix` and its `docs/NIX_CI.md` |
| Which GitHub inputs of `flake.lock` may be fetched | `src/server/ci_lock_pins.rs` |
| The call into `playpen-nix`, and its results as Shelter's statuses, reports and log text | `src/server/ci_guest.rs` |
| The test results of checks and their limits | `src/server/ci_report.rs` |
| Proposal checks: the rule for all systems, stored runs, live logs, the checkout a VM gets | `src/server/ci.rs` |
| The job queue, manifests and their diff, publishing | `src/server/ci_automation.rs` |
| Signing and serving the published packages | `src/server/nix_cache.rs` ([nix-cache.md](nix-cache.md)) |

Build the VMM and the guest image from the Playpen revision pinned in `flake.nix`, which must be
the one in `Cargo.toml`: library and guest scripts change together.

```sh
export SHELTER_CI_VMM="$(nix build .#ci-guest.vmm --no-link --print-out-paths)/bin/playpen-vmm"
export SHELTER_CI_IMAGE="$(nix build .#ci-guest.image --no-link --print-out-paths)"
```

Unset `SHELTER_CI_LIBKRUN` from the old configuration. `SHELTER_CI_IMAGE` now points to a Playpen
image directory, not an ext4 file. Leave both new settings unset to disable runs.

Opening or pushing a new revision of an open or draft proposal automatically queues `nix flake
check` for its exact tip. The **Checks** tab opens on that tip; maintainers can also manually
rerun checks or select a different merge-group boundary. Results do not transfer to a new commit.
With runners for several systems, each system gets a check, and a rerun repeats all of them. The
commit is pending until every one is over and passes only if each does; a queued check of a system whose
last runner is gone doesn't count, but one whose runner is paused or stopped does. The page, the merge gate and the
automatic merge of lock updates share that rule (`ci::run_status_sql`). After a failure, the tab shows the output of a system where it failed.
A commit without a `flake.nix` at its root has nothing to run, so its check passes and the log says so.

The same push queues an evaluation of the tip (`kind = 'eval'` with `proposal_number`, unless a job
has evaluated the commit), without which the **Nix impact** card has no outputs to compare. It is a job
of its own, so it neither delays nor changes the check. It runs after checks, trunk jobs and the
evaluations that visits to the Flake page queue, and doesn't count toward the limit of those.

The card also compares what evaluating the tip and trunk cost (`EvalCost`): allocated bytes, thunks and
function calls. The guest puts them into the manifest as `stats`, and Shelter keeps them in
`sandbox_jobs.eval_stats`. They don't vary with the load of the host, as times do. They are compared only
between jobs with the same `image_id` and `target_system`, and a partial evaluation stores none. The card
never affects the checks or merging.

A push or merge that moves the default bookmark queues a separate job: Nix evaluates the new tree,
builds added or changed `x86_64-linux` package derivations, and runs flake checks. The old tree's
manifest comes from the finished job that evaluated it with the same guest image
(`sandbox_jobs.image_id`); without one, Nix evaluates the old tree too.
See the evaluated outputs, change list and build log on the [Flake page](flake-page.md).

[ROM](https://github.com/manic-systems/rom) monitors Nix in the jailed workload VM. Evaluation
and builds have no network or host credentials. Separate fetch VMs never mount the checkout or
run a proposal's builders. They fetch public GitHub inputs from `flake.lock` and stage the
required build outputs from `cache.nixos.org`. On a cache miss, a supported fixed-output source
can be downloaded from an allowlisted public endpoint only if it matches the declared hash
and exact Nix store path. Repository `nixConfig`, other hosts, and arbitrary build-time network
requests do not grant egress.

Jobs of the default bookmark save what they build in the build cache of their project, whether or
not the checks pass, so the next job does not rebuild its dependencies. Proposal checks and Flake
page evaluations only read it, and no project sees the cache of another. A commit with private inputs
uses another cache, for each set of them (`build_cache` in `ci_shelter_pins.rs`): any job can take a
path out of its cache if it knows the hash, which `flake.lock` tells. What fetch VMs download is kept
for all projects, and each VM checks its signatures or content addresses again. Between jobs the
server shrinks both to their size limits and deletes the build caches of deleted projects and of
other guest images.

Builds and checks also run in the Nix sandbox inside the VM. A build sees only the inputs it
declares, so one that reads other files fails here even if it passes on a computer without the
Nix sandbox.

Jobs have bounded fetch, build and log sizes. Checks may write test results in JUnit XML or CTRF
JSON, and `nix-support/failed` to fail although Nix built them; [docs/operations.md](../docs/operations.md#test-results)
has the rules for their authors. The guest's `playpen-nix-report` turns the results into one JSON of
at most 256 KiB, a summary and up to 2,000 tests, and `ci_report.rs` checks its limits again. A report
never changes the status, and one that is dropped leaves a line in the log. One without any test is
not stored, and the others are stored as printed.

A report belongs to its run: the next run of the commit clears it, and so does a revision of the
proposal in which the commit is no longer the tip of a group. `proposalCheck` and the live
stream (`ci::follow`) carry only its summary and hash (`CheckReportHead`), since an open proposal
page renders again at each change in the project. The Checks tab (`check-results.tsx`) asks for the
tests with `proposalCheckReport` once it shows the run, and again only for another hash; if another
run has replaced that report, it offers a refresh. The names
and texts in a report are the project's: show them as plain text, without links.

#### 6. Review Popover, Merge Dialog & Conflict View
- **Review popover (`306:10934`, `412:3389`):** Shows revision & reviewed-change count, optional **Scope** radio box when >1 group exists (`Group N` vs `All unmerged`), verdict radios (`Comment`, `Approve`, `Request changes`), optional summary textarea, pending inline comment count, and `Submit review`.
- **Merge dialog (`306:10628`, `412:3420`):** Offers `Keep all N changes (rebase)` vs `Squash into one change` with a dry-run VCS preview (`trunk() old → new`, remaining groups auto-rebased onto new trunk on partial merge, source ref & issue disposition). For bookmark final merges, includes checkboxes to delete the bookmark and close linked issues; for anonymous or partial merges, clearly states that `pr-<N>` auto-deletes and linked issues close only when the final group merges.
- **Merge with dependencies** ([linked-proposals.md](linked-proposals.md#merging-a-set)): a second button in the merge status card of an open proposal with unmerged dependencies. Its dialog lists the merge order with what each proposal lacks, and shows what merged after a partial result.
- **Conflict view (`306:10663`):** Shown when a proposal conflicts with `trunk` or when a partial-merge auto-rebase introduces conflicts on a later group. Displays a red banner with `Checks paused`, copyable `$ jj rebase` / `$ jj resolve` / `$ shl push` (or `$ shl fetch` + `$ shl pr`) steps, oldest-at-top rebased preview stack (`trunk() · new base` at top → conflicted change → descendants inheriting conflict), and a **`Sides | Conflict markers`** 3-way viewer (`Base`, `trunk changed it to`, `This change wants`).

---

## Backend Implementation Plan

Scope: everything except Section 5's React UI. The Treat RPCs and REST endpoints the UI will call are included.

### Decisions

| Topic | Decision |
| --- | --- |
| D1: Push authentication | Every protocol request needs an authenticated caller (`ProtocolCaller`: Bearer API token, or HTTP Basic with the token as password; else `401 unauthorized`), and so do the Git Smart HTTP routes. Proposal ref updates require a caller who is the proposal's author or a project maintainer; other bookmark and tag pushes are open to any caller, except the target's default bookmark: a direct push that creates, moves, or deletes it needs `trunk_moved_by_admin_push` and a project admin (`403 trunk_push_forbidden`), and the commits a move lands must have verified SSH signatures (as the signature gate has it) with `trunk_merge_changes_signed` and no conflicts with `trunk_merge_no_conflicts` (`409 unsigned_commits`, or `409 trunk_rule` for conflicts only). The same holds in a wiki for each bookmark that a release pins, which nobody can delete (`409 bookmark_pinned`); see [embedded-subprojects.md](embedded-subprojects.md#merge-rules). Server merges (`Authority::Server`) are exempt; they pass the merge gates instead. See [authentication.md](authentication.md). |
| D2: Checks gate | With `trunk_merge_checks_pass`, merging requires a passing run of the exact base and tip. Pushing an open or draft proposal's revision queues that check automatically; maintainers can rerun it. A server without sandbox CI reports `not_configured` and does not block. A registered remote runner counts as CI, also while it is paused or stopped, and after its removal if it ever connected (`ci_runners::checks_configured`), so only a project admin can waive a check. Projects default to checks not required. A wiki never requires checks and queues none. |
| D3: Proposal tables | Dropped and recreated. A one-time step in `db::sync_schema` dropped the first proposal schema's tables (`proposals.from_bookmark`) and their work items; it was removed once the deployed databases had run it, so the code knows only the current schema. |
| D4: Retained history | Proposal history is pinned forever, like GitHub's `refs/pull/*`: every proposal head and every source or target bookmark position of an open proposal that a push deletes or replaces by a non-descendant is pinned, also after the proposal merged or closed. Fast-forwards pin nothing (the old head stays reachable). Reviewed commits and squash-merged originals are ancestors of pinned heads. Only an operator's `shelter-server unpin` removes a pin. |

### Amendments from the codebase

| # | Finding | Amendment |
| --- | --- | --- |
| G1 | Resolved: every `/api/shelter/v1/*` route and the Git HTTP middleware take the caller ([authentication.md](authentication.md)); API tokens come from the web UI, the device grant (`shl`), and `shelter-server token`. | Done (D1). |
| G2 | Bookmark `pr-42` and proposal `pr-42` both map to `refs/remotes/origin/pr-42` in the CLI, and bookmark `pr-42/x` can't coexist with that ref file. | `shelter_proto::refs::is_reserved_bookmark_name`: `pr-N` and `pr-N/...` are reserved: a push creating such a bookmark is `INVALID`, a project's default bookmark can't be one, and the CLI skips such server bookmarks on fetch. |
| G3 | The CLI's `write_bookmark_refs` deletes every `refs/remotes/<remote>/*` that is not a bookmark on a full fetch, and `import_some_refs` with `auto-track-bookmarks` could track `pr-42@origin`, creating a local `pr-42` that `shl push --tracked` would push as a bookmark. | Proposal refs are imported by hand like tags (`import_tags`): `RemoteRef { state: New }` set in the jj view in the same transaction that writes the Git ref under `lock_refs`, reusing `abandon_unreachable_commits` and `record_rewrites` (which rebase `@` onto the server-rebased stack). `pr-*` names are excluded from the bookmark import filter and from the bookmark ref deletion set. |
| G4 | `prune::plan_rewrite` keeps only what the current view reaches, and `jj_repo::mirror` refuses an old operation once any of its refs was pruned. | A pin set per project (never part of `View`, never fetched), stored as deltas: `StoredOperation.added_pins`/`removed_pins`, applied to the table `shelter_pins` in the operation's insert transaction and to `Project::pinned_commits` in memory (load reads the table, refresh applies deltas), so operations never copy the set. The publish path pins the old target of every proposal ref, of every bookmark that is an open proposal's `source_ref` (looked up before the write lock), and of every open proposal's `to_bookmark`, when the push deletes it or moves it to a non-descendant, for anonymous callers too; plus `Publish::pins`; only commits not pinned yet. Prune keeps them; `shelter-server unpin` removes them. History (Evolution, interdiffs, merged groups) is read by commit ID in the current snapshot, where unreachable commits are indexed as hidden commits; nothing depends on `at_op`. All server processes must be upgraded together (`docs/operations.md`): an older binary drops fields it doesn't know. |
| G5 | Operations live in `Storage` and proposal rows in SeaORM: no transaction spans both. A push hook on `pr-N` also misses bookmark proposals moved by a plain `shl push`. | Revisions are derived from the operation log by an idempotent indexer with the cursor `projects.proposals_op_seq`, run after every accepted publish (where `projects::advance` runs) and at startup. Create writes DB rows first, then publishes; the reconciler deletes an anonymous proposal without revisions whose `pr-N` never appeared. A server merge writes `proposals.pending_merge` (planned targets and remaps), publishes, then finalizes; the reconciler finishes the intent if the log holds its operation, else drops it. |
| G6 | `fetch::view_key` and the Git HTTP clone cache hash the whole view, and cached full clones send that view. | Clone cache keys and headers cover bookmarks and tags only. Proposals are not advertised over Git HTTP. |
| G7 | No CI system exists. | D2 (resolved: sandbox CI enforces the checks gate; a server without it does not block). |
| G8 | jj signs only with its own signing backends, and server-written commits carry committer `Shelter <shelter@invalid>` (`jj_repo::settings`). | Merge jobs use settings with the merging user as committer. A group whose base is already the target is fast-forwarded (nothing rewritten, signatures kept). `ShelterBackend::write_commit` signs with the server's key while `job::sign_with` is in effect (Open Question 1). |
| G9 | `sync_schema` only adds; the `from_bookmark` swap and the NOT NULL `proposal_reviews.op_seq` break existing databases. | D3. |
| G10 | `RefUpdateResult.is_tag` and `RefChange.is_tag` are field 2, a varint. | `enum RefKind { BOOKMARK = 0; TAG = 1; PROPOSAL = 2; }` takes field 2, wire-compatible with old clients and stored operations. |

### Milestones

| # | Scope | Depends on |
| --- | --- | --- |
| P0 | Identity on protocol POSTs and REST writes; API token issuance | — |
| P1 | Proposal ref namespace in the protocol, storage, fetch, push, prune, and the jj mirror | P0 |
| P2 | Schema: TypeIDs, enums, entities, D3 migration | — |
| P3 | Stack engine: choke points, groups, reconciliation, approvals, gates | P1 |
| P4 | Lifecycle, operation-log indexer, REST and RPCs | P0, P2, P3 |
| P5 | Server merge and auto-rebase | P4 |
| P6 | Review data: reviews, diff threads, file views, change reviews, Evolution, interdiffs | P4 |
| P7 | `shl pr` CLI | P1, P4 |

**P0 — Identity.**
- Every route under `src/routes/api/shelter/v1/` extracts `ProtocolCaller` and hands the `user::Model` to `api::project_post` / `project_patch` / `project_delete`; the push builds its `PushContext` (proposal refs and trunk rules) with `proposals::access::push_context(db, project_id, &caller)`.
- REST writes: `src/routes/api/v1/projects/[...rest]/{post,patch,delete}.rs` behind `ApiCaller`, dispatched by `src/server/rest.rs`, JSON bodies with a size limit.
- Tokens: a server subcommand beside `prune` (`token create --user <login> [--name]`, printing the token once), and `SignedIn` RPCs `api_tokens`, `create_api_token`, `revoke_api_token` for a later settings page.
- `can_maintain` moves out of `projects::read_project_header` into one role check shared by RPCs, REST, and push.
- Tests: a bearer token authenticates protocol and REST requests; a wrong token is `401`; no header stays anonymous.

**P1 — Proposal ref namespace.**
- `api.proto`: `View.proposals = 4`, `FetchRequest.proposals = 6`, `PushRequest.proposals = 8`, `RefKind` (G10). `storage.proto`: `StoredOperation.added_pins = 9`, `removed_pins = 10`. `ServerInfo.capabilities` advertises `proposals` (`shelter_proto::http::CAPABILITY_PROPOSALS`); protocol proposal updates can't be forced. `docs/protocol/specification.md` describes all of it.
- `shelter_proto::refs`: `proposal_ref_name(n)`, `is_proposal_ref_name`.
- `push.rs`: `push(project, request, &PushContext)` is a thin wrapper over the reusable `publish(project, Publish { packs, pack, updates: Vec<(RefKind, RefUpdate)>, pins, description, client, context: &PushContext, authority: Authority::{Protocol, Server} }) -> ApiResult<PushResponse>` that REST create, protocol push, and merge share; `Authority::Server` may create and delete proposal refs. `PushContext { writable_proposals, source_bookmarks, target_bookmarks }` holds the database facts (`api.rs` fills it from P4's `proposals::access::push_context`). Proposal updates must target an existing ref with a normal target (no create, no delete through the protocol); a close deletes `pr-N` through its own operation, so a push racing a close fails its CAS. Reserved bookmark names (G2). Pins (G4): ancestry for the non-fast-forward rule comes from the commit graph plus the push's overlay.
- `fetch.rs`: `View.proposals` holds exactly the requested names that exist, and their commits join the pack; none by default. Clone cache keys (G6).
- `prune.rs`: roots are bookmarks, tags, proposals, and pins. `jj_repo::mirror`: proposal targets join `head_ids`, not the bookmarks.
- `api.rs`: `/view` includes proposals (the CLI's lease check reads them); `ops` reports `RefKind`.
- Tests (`src/tests/{api,conformance,prune}.rs`): proposal create via push rejected; update by a non-author rejected; reserved bookmark rejected; default fetch omits proposals, named fetch returns them with commits; prune keeps proposals and pins; proposal pushes leave the clone cache key alone; an old client decodes `RefKind` as `is_tag`.

**P2 — Schema.** The TypeIDs and enums of Section 3 (`src/server/typeid.rs`, `src/lib/typeid.ts`, `src/server/enums.rs`), the entities under `src/server/entities/`, `projects.proposals_op_seq`, `proposals.pending_merge`, registration in `db::sync_schema` with the D3 drop (since removed), and [database-schemas.md](database-schemas.md). Tests in `src/tests/entities.rs`: constraints and cascades.

**P3 — Stack engine** (`src/server/proposals/stack.rs`, a job under `Limits::revset_timeout`).
- Order `P = base..head` parents first. A cut at index `i` (not `head`) is valid iff every commit after it has all parents inside `P` at index ≥ `i`: one pass with a suffix minimum of parent indices. Ancestry of the cut follows from `P ⊆ ::head`.
- Partition into groups by the cut points, reconcile broken cuts (Section 4, step 4), evaluate approvals per `(change_id, commit_id)` and the gates (role, approvals, checks of the exact candidate (`passed`/`failed`/`pending`/`missing`), `conflicted_commits`, next in line, drafts above).
- Unit tests on synthetic graphs: linear, diamond, merge from trunk, abandoned and squashed boundaries.
- Implemented: `src/server/proposals/stack.rs` (its module doc lists the API and proves the cut rule). `load` caps a stack at `MAX_STACK_COMMITS` (1000, else `422 stack_too_large`), without those that landed before, and `MAX_WALKED_COMMITS` (20,000) with them; everything after loading is pure (`Stack::partition`, `reconcile`, `approvals`, `gates` → `MergeGates`), fed by P4 from database rows. Real-repo test: `src/tests/proposals_stack.rs`.

**P4 — Lifecycle** (`src/server/proposals/`).
- Create (bookmark-backed, or anonymous with packs and head), edit title/body, draft/ready, close/reopen (reopen recreates `pr-N` at the last pinned head), add/move/remove cuts with events.
- The indexer (G5): a change to `proposals[pr-N]`, or to a bookmark that is an open proposal's `source_ref`, records a revision (`pushed`, or `group_merged` for an operation matching a merge intent) and reconciles cuts; a deleted source bookmark closes its proposal; a missing `to_bookmark` fails the gates with `target_missing`.
- REST under `/api/v1/projects/{owner}/{name}/proposals`: `POST`, `GET ?state=&author=`, `GET/PATCH /{n}`, `PUT/DELETE /{n}/cuts/{change_id}`, `POST /{n}/merge?dry_run=`. Matching Treat RPCs for the web UI.
- Tests: both create paths, indexer idempotence and crash recovery (rows without an operation, an operation without rows), authorization.
- Implemented (`src/server/proposals/`; `POST /{n}/merge` is P5's):
  - `access.rs`: `push_context(db, project_id, caller)` for protocol pushes: writable `pr-N` refs are the caller's anonymous proposals, or all of them for a maintainer (`can_maintain`), none for an anonymous caller; source bookmarks of draft/open bookmark proposals; target bookmarks of all draft/open proposals.
  - `indexer.rs` (module doc): `index_project(state, project, actor: Option<(op_seq, UserId)>)`, serialized per project by `indexer::lock`, walks `(projects.proposals_op_seq, current]`; one transaction per operation holds its revisions, cut fixes (`cut_reconciled`), closes (`state_changed`), and the cursor. Operations older than a proposal and heads equal to its latest revision record nothing, so reruns are idempotent. Afterwards every draft/open proposal is caught up with the current view (a bookmark proposal's revision 1 at create, a bookmark moved while closed, a deleted source bookmark). `api.rs` runs it after every accepted protocol push (actor: the caller, for the operation it wrote); creates and reopens run it too. P5 extends `revision_trigger` (the one place triggers are chosen) for `auto_rebased`/`group_merged` and calls `index_project` after its operation. `indexer::reconcile` runs at startup after `projects::reconcile`: it deletes anonymous proposals with no revision whose `pr-N` is absent (crashed creates), then indexes each project with draft/open proposals.
  - `service.rs` (module doc): `create`, `update` (title, body, `draft`/`open`/`closed`, reopen), `set_cut` (add, or move with `replaces`), `remove_cut`, `list`, `detail`. An anonymous create reads its stack from the commit graph plus the uploaded packs before they are published, so `empty_proposal` and `bad_cut` precede every write; its `pr-N` publish runs after the rows commit, and a failed publish deletes them. Closing an anonymous proposal publishes the deletion of `pr-N` (pinning its head); reopening recreates it at the latest revision's head. Writes hold `indexer::lock`. Gates use the caller's role (`admin` for a server admin or the owner, else an accepted collaborator's role) and approvals from `proposal_reviews` (author excluded); a missing target or source bookmark, or an unreadable stack, is the summary's `gate_error` (`target_missing`, `source_missing`, `stack_unavailable`), and the stack shown is then the latest revision's. A new title is one line without control characters (`400 bad_title`), like the title of an issue; one stored before that rule shows as it is, and an edit that sends it back keeps it.
  - `dto.rs`: `ProposalSummary` (`number`, `source_ref`, `source_kind`, `state`, `head_commit_id`, `base_commit_id`, `revision`, counts, `next_group_mergeable`, `gate_error`, `closes`), `ProposalPage { proposals, more }`, `ProposalDetail { proposal: ProposalSummary, body, issues, latest_revision, commits, groups, cut_issues, can_edit }`, snake_case on the wire (as are the stack engine's gate types).
  - REST (`src/server/rest.rs` module doc): `GET proposals?state=&author=&source_ref=&offset=&limit=` → `ProposalPage`; `GET proposals/{n}`, `POST proposals` (`201`), `PATCH proposals/{n}`, `PUT proposals/{n}/cuts/{change_id}` (`{ "replaces"? }`), `DELETE proposals/{n}/cuts/{change_id}` → `ProposalDetail`. Error codes: `proposal_not_found`, `proposal_exists`, `proposal_merged`, `proposal_closed`, `not_allowed` (403), `bad_cut`, `cut_not_found`, `bad_title`, `bad_source`, `bad_state`, `bad_commit_id`, `unknown_commit`, `unrelated_commits`, `packs_checking` (503), `empty_proposal`, `issue_not_found`, `bookmark_not_found`, `bookmark_conflicted`, `target_missing`, `source_missing`, `stack_too_large`, `stale_state`.
  - Links (`links.rs`, [linked-proposals.md](linked-proposals.md)): `GET proposals/{n}/links` → `ProposalLinks { outgoing, incoming }`, each `{ kind, path, number, title, state, checks }`; `POST proposals/{n}/links` with `{ "to": "owner/name#N", "kind": "depends_on"|"related" }` (`201`; `#N` names a proposal of the same project) and `DELETE proposals/{n}/links/{owner}/{name}/{m}` → the updated `ProposalLinks`. `checks` is the status of the check of the latest revision's head (`queued`, `running`, `passed`, `failed`, `timed_out`, `error`), or `null` without one. Error codes: `bad_reference`, `bad_project_path`, `project_not_found`, `proposal_not_found`, `self_link`, `link_exists`, `link_cycle`, `link_not_found`, `not_allowed`, `proposal_merged`, `proposal_closed`. RPCs: `proposal_links`, `add_proposal_link`, `remove_proposal_link`.
  - Merging a set (`links.rs`, [linked-proposals.md](linked-proposals.md#merging-a-set)): `POST proposals/{n}/merge-set?dry_run=true` → `MergeSetPlan { proposals: [PlannedMerge { path, number, title, state, to_bookmark, head_commit_id, merged_groups, gates, pin_update_after, error }], ready }`, dependencies first; `POST proposals/{n}/merge-set` with `{ "proposals": [{ path, number, head_commit_id }] }` → `MergeSetResult { merged, failed: { proposal, error }, not_tried }` once one has merged. Before that it fails with `409` `stale_state`, `not_mergeable` (`details.proposals`), or the error of the first merge. RPCs `plan_merge_set` and `merge_set`. Tests: `src/tests/proposals_merge_set.rs`. An earlier proposal that moves the target of a later one can make it not ready (`links::spoiled_by`). A proposal that someone else merged at the confirmed head counts as merged. The whole set runs in one `merge::uninterrupted` task.
  - RPCs (`rpc.rs`, the one home of the web's proposal RPCs, `SignedIn`): `project_proposals`, `proposal_detail`, `create_proposal` (form action `NewProposalForm`, bookmark source only), `edit_proposal` (form action `EditProposalForm`), `set_proposal_state`, `add_proposal_cut`, `move_proposal_cut`, `remove_proposal_cut`; `merge_proposal` and `preview_merge` take `MergeOptions` (no squash message); `create_proposal_thread` takes a `ThreadDraft`.
  - Tests: `src/tests/proposals.rs`.
  - Review fixes (supersede the notes above where they differ):
    - `create` holds `indexer::lock` from the `proposal_exists` check through the rows, the `pr-N` publish, and revision 1, so two creates from one bookmark cannot both succeed. A scoped number whose `pr-N` is in the view is skipped (never reused). A failed `pr-N` publish deletes the rows only when `pr-N` did not publish anyway (`push::publish` can fail after writing its operation). After indexing, `pin_latest` pins the recorded head and base with a pins-only operation (no write when already pinned), so a push racing the create cannot leave them unpinned; reopen does the same.
    - Close pins the latest revision's head and base and the live ones: in the `pr-N` deletion for an anonymous proposal, in a pins-only operation for a bookmark proposal (D4). Reopen writes the row first, then recreates `pr-N` (a failure reverts the row). The indexer closes an open anonymous proposal that has a revision, no `pending_merge`, and no `pr-N` (`state_changed` reason `ref_deleted`), so a close or reopen that crashed between the operation and the rows converges; a proposal the indexer closes is pinned with `pin_latest`.
    - Every locked write (`update`, `set_cut`, `remove_cut`) first runs `merge::recover`. `set_cut` with `replaces` that is not a cut is `404 cut_not_found`, also when `replaces == change`.
    - `service::target` refuses (`409 stale_state`) a `projects` row whose ID is not the registry project's. Reads (`list`, `detail`, `current`, the merge plan) evaluate on one snapshot and the view of its operation (`snapshot_view`). A stack load that times out is `stack_unavailable`, not an error of the whole list.
    - Gates count only maintainer approvals (Section 4, step 5); `ApprovalGate { count, total, required, satisfied }`.
    - A merged proposal has no unmerged groups (no partition): `group_count` is its merged groups, `change_count` and `head_change_id` come from the frozen groups' `merged_change_ids`, and `commits` lists what the groups put on the target (`merged_base_commit_id..merged_head_commit_id` of each).
    - `indexer::reconcile` (startup) deletes `pr-N` refs that no draft/open proposal or merge intent owns (orphans), and takes its no-work shortcut only when the project has no draft/open proposal, no merge intent, no proposal merged after the cursor, and no orphan `pr-N`.
    - Creating and editing run in a task of their own (`merge::uninterrupted`), so they finish when the client leaves. The indexer deletes an anonymous proposal that has neither a revision nor its `pr-N`. An index run that fails after its operation was published is tried again in the background (`indexer::retry`: after 1 s, 5 s, 30 s, 2 min, then every 10 min).
    - Every transaction here starts with SQLite's write lock (`projects::write_txn`): one that reads first and then writes would fail at once, whatever the busy timeout, when another writer comes in between. Everything that waits for `indexer::lock` reads the project after it (`service::locked`), so a merge follows the rules of its turn.
    - A title has at most 200 characters (`bad_title`), a description 64 KiB (`bad_body`), on the web, in REST and for `shl`. The web's edit form sends what it was opened with: only what its user changed is written, and it is `409 stale_state` if someone else changed the same. Reopening on the web makes a former draft a draft again; REST sets the state it is given.
    - Not fixed: a revision's actor is lost when one indexer run covers another caller's push (needs the pushing user stored in `StoredOperation`); Treat RPC errors carry no structured `details` (`treat::Error` has no data field), so the RPC `merge_proposal` reports gates and conflicted paths in the message only.

**P5 — Merge and auto-rebase.**
- Job: land `G_1..G_m` by fast-forward, rebase, or squash (`merge_commit_trees` and a new commit); `409 merge_conflict` with the conflicted paths under `trunk_merge_no_conflicts`; rebase the remaining stack and record which commits stayed conflict-free. The job's scratch `Session` ends with the job, so the job returns the new objects.
- Pack them (`PackWriter`), `ingest_pack`, then `publish` `bookmarks[to_bookmark]` and `proposals[pr-N]` (or the source bookmark; deleted after the final group of an anonymous proposal), inside the `pending_merge` intent (G5). Retry on `STALE`, else `409 stale_state`.
- Finalize: freeze the groups, remap clean approvals, revision and event, final-merge state.
- Tests: each strategy, partial merge with a conflicting later group, concurrent push during merge, recovery of an interrupted intent.
- Implemented (`src/server/proposals/merge.rs`, module doc):
  - REST `POST proposals/{n}/merge?dry_run=` with `MergeRequest { groups (default 1), strategy (default rebase), message (squash of one group), delete_bookmark, close_issues (default true) }` → `MergeResult { dry_run, op_seq, old_target, new_target, merged_groups: [MergedGroup { group_id, merge_order, strategy, base_commit_id, head_commit_id, change_ids, commits, fast_forward }], remaining: [MergedCommit { change_id, old_commit_id, new_commit_id, conflicted }], proposal }`; RPC `merge_proposal`. Errors: `409 not_mergeable` (`details.groups`: the gate reports), `409 merge_conflict` (`details.paths`, `details.truncated`), `409 signature_required`, `409 stale_state` (after 3 plans), `400 bad_groups`, `400 bad_message`, and P4's `target_missing`/`source_missing`/`proposal_merged`/`proposal_closed`. REST error bodies carry `details` when an `ApiError` has them (`ApiError::with_details`).
  - Fast-forward is per commit: a commit whose parents stay is kept (signatures kept). Rewritten commits name the merger as committer, with the display name and the noreply address of their GitHub account (`server_commit::signature`), since the address of the account is private. The server signs one when every commit it replaces counted as signed, and leaves the others unsigned. `trunk_merge_changes_signed` refuses a merge that rewrites a landed commit only without `trunk_merge_server_signed`. Squash makes one commit per group (3-way merge of the target with the group tip against its outside parents), authored by the group's first change's author.
  - Frozen groups: `merged_base_commit_id..merged_head_commit_id` is exactly what the group put on the target (head = own tip, rebased tip, or the squash commit), `merged_change_ids` the original change IDs, `merged_op_seq` the merge's operation.
  - Order: plan → ingest → write `pending_merge` (`PendingMerge`, with `base_seq`) → publish (pins the old head and each landed group's original tip) → record `op_seq` → finalize (one transaction, clears the intent) → `index_locked` with the merger as actor. The indexer recognizes a merge's operation by `merged_op_seq` and records `group_merged` (also for a fast-forwarded partial merge, whose head stays but base moves); a final merge records the proposal's last `group_merged` revision with head and base at the new target (an empty stack), whatever became of the source ref. Every indexer run (so startup reconcile and every merge) first runs `merge::recover`, which finalizes an intent whose operation (a `to_bookmark` change old → new target) is in the log, else drops it. A merge runs in a task of its own (`merge::uninterrupted`), so a dropped request doesn't stop it, and reads the caller again under the lock (`auth::active_user`). When something fails after the intent is written, `recover` runs at once: if the operation landed, the merge succeeds.
  - `job::Session::objects` hands a job's written objects out; `rest::project_post` takes the query.
  - Tests: `src/tests/proposals_merge.rs` (a `#[cfg(test)]` hook `merge::hooks::BEFORE_PUBLISH`, keyed by project path, pushes concurrently).
  - Review fixes (supersede the notes above where they differ):
    - `MergeRequest.head_commit_id` (required; RPC `merge_proposal` takes it too) is the head the caller saw: a different stack head at plan time is `409 stale_state`, never a re-plan onto it. Each plan (also a retry) first runs `indexer::index_locked`, so cuts of concurrent pushes are reconciled before planning. Only a `STALE` target retries; a `STALE` source is `409 stale_state` at once.
    - The source ref is always compare-and-swapped from the planned head, also when it stays (fast-forwards, a final merge without `delete_bookmark`).
    - `PendingMerge` also records the source ref and its old and new head; `recover` matches an operation only when the server published it (`client` `shelter-server`), it moved the target old → new, and it moved the source old → new (or left it alone when it stays). An error from `push::publish` keeps the intent and runs `recover` (the operation may have been written). `recover` selects every proposal with `pending_merge`, whatever its state; finalizing a final merge clears `closed_at`.
    - A merge never deletes or moves its source bookmark when that is the project's default bookmark (`409 bookmark_in_use`) or one that a release pins (`409 bookmark_pinned`). A final merge leaves it at its head, `delete_bookmark` is refused, and so is a partial merge that would rewrite it. `push::publish` checks this again when it writes the operation, for a pin that was set or a default bookmark that was changed after the plan. `delete_bookmark` is also `409 bookmark_in_use` for a bookmark another draft or open proposal uses as source or target.
    - A stack root whose parents already include the target is kept (fast-forward), not rewritten onto the target alone.

**P6 — Review data.**
- Reviews with `proposal_review_commits` and pending diff comments, `proposal_file_views`, `proposal_change_reviews`, the Evolution matrix (transition per change ID across revisions), and interdiffs (`Snapshot::compare` by commit ID).
- Anchoring a thread to the change that last touched a line, and porting it across revisions (`Addressed in rev N`), needs per-line blame within the stack and a line map between commits (`jj_lib::annotate`, still "Later" in [project-reads.md](project-reads.md)). It ships as its own step after the rest of P6.
- Implemented (P6a; diff threads are P6b's):
  - `reviews.rs` (module doc): `submit` records `proposal_reviews` at the current operation (`target_group_id` for a group scope) and `proposal_review_commits` for every `(change_id, commit_id)` of the group or the whole unmerged stack, and submits the reviewer's pending diff comments (`review_id` set, `is_pending` cleared) in the same transaction. The author may only comment (`403 not_allowed`), a `commented` review needs a body or a pending comment (`400 empty_review`), merged and closed proposals take no verdict (`409 proposal_merged` / `proposal_closed`) and no new pending comments, only the ones held before, with a `commented` review. `proposal_file_views.commit_id` holds a content fingerprint, not a commit ID: a BLAKE3 hash of the path's tree values on both sides of the combined diff (the merge base of `base` and `head` to `head`), so a mark survives pushes that leave the file's combined diff alone. `proposal_change_reviews` is valid while the stack holds that commit. `progress` gives the caller's valid marks and totals (`2 of 4 reviewed`). `timeline` merges `thread_comments`, reviews, `proposal_events` (payload as JSON text), and revisions by time.
  - `evolution.rs` (module doc): the matrix loads each revision's stack from its pinned commits; a cell's transition compares with the previous readable revision (`rebased`/`auto_rebased` when jj's `rebase_to_dest_parent` of the old commit onto the new parents gives the new tree and the description is unchanged; `merged` from merged groups' `merged_change_ids`). Interdiffs use the new `Snapshot::interdiff` (`src/server/repo/diffs.rs`, `jj interdiff`): `rebase_only` when empty with an unchanged description.
  - REST: `GET proposals/{n}/{reviews,progress,timeline,evolution}`, `GET proposals/{n}/interdiff?from=&to=&hide_rebase_only=` (defaults: the latest revision and the one before), `POST proposals/{n}/reviews` (`201`), `PUT/DELETE proposals/{n}/files/viewed/{path…}` (the path is in the URL, since `DELETE` takes no body), `PUT/DELETE proposals/{n}/changes/{change_id}/reviewed`. Errors: `group_not_found`, `file_not_changed`, `change_not_found`, `revision_not_found`, `stack_unavailable`, `empty_review`.
  - `timeline` gives a page: at most 25 entries, and fewer when their texts are longer than 128 KiB, as for the replies of an issue. `?until=` takes the `earlier` of a page for the one before it, and `reviewers` has the latest review of everyone on each group.
  - RPCs: `submit_proposal_review`, `proposal_reviews`, `proposal_review_progress`, `set_proposal_file_viewed`, `set_proposal_change_reviewed`, `proposal_timeline`, `proposal_evolution`, `proposal_interdiff`.
  - Tests: `src/tests/proposals_reviews.rs`.
- Implemented (P6b, diff threads): `src/server/proposals/threads.rs` (module doc: anchor, positioning, comments, resolve, errors) over `src/server/repo/annotate.rs` (`Snapshot::file_texts` of either diff side under `max_diff_side_bytes`, `Snapshot::line_origin` blaming one line within `base..commit` with `jj_lib::annotate`, `map_line` by jj's line diff). A `new`-side thread anchors to the change that last touched the line in its revision's stack (an untouched line, or the `old` side, to the commented change); at revision `V` its line maps from the anchor commit's text to the anchor change's commit in a group landed by `V` (its range, or the squash commit for a squashed group, which holds every change of it) or else in `V`'s stack, else it is outdated (`rewritten`, `anchor_lost`, `too_large`) with `addressed_in` the first revision after its own where it was. Pending comments (`is_pending`, no review) are visible to their author only. REST: `GET proposals/{n}/threads?revision=` → `DiffThreads` (threads plus per-file `threads`/`unresolved` counts), `POST proposals/{n}/threads` (`201 DiffThread`), `POST …/threads/{id}/comments` (`201 DiffComment`), `PATCH`/`DELETE …/comments/{comment_id}`, `PUT`/`DELETE …/threads/{id}/resolved`. RPCs (in `rpc.rs`): `proposal_threads`, `create_proposal_thread`, `reply_proposal_thread` and `edit_proposal_thread_comment` (form actions), `delete_proposal_thread_comment`, `resolve_proposal_thread`. Tests: `src/tests/proposals_threads.rs`.
- Review fixes (reviews, threads, evolution, annotate):
  - `submit` holds the project's `indexer::lock` from loading the proposal through its commit (no review lands on a proposal closed or merged meanwhile), and takes the `head_commit_id` that the reviewer saw (`SubmitReview`), which a verdict needs (`400 bad_commit_id`) and a comment may leave out: when it is not the stack's head, `409 stale_state` and nothing is recorded. Approvals are accepted from anyone signed in; `ProposalReviewView.counts` marks those that count (decision 1: project maintainers other than the author).
  - `set_file_viewed` computes the combined diff before its transaction: no jj job runs inside a database transaction in `src/server` (audited: `projects.rs`, `indexer.rs`, `merge.rs`, `service.rs`, `storage.rs` transactions are SQL-only).
  - Thread replies and deletions lock the thread row first (one transaction each); a deletion decides emptiness after deleting, so a concurrent reply is never cascaded away. Other users' pending comments are filtered in SQL. Bounds: `MAX_THREADS` (1000) threads and `MAX_COMMENT_BYTES` (16 MiB) of diff comment bodies per proposal (`409 thread_limit` / `comment_limit`), without what other users hold for a review, which is at most `MAX_PENDING` (200) comments and `MAX_PENDING_BYTES` (2 MiB) each; `MAX_REVIEWS` (1000) reviews per proposal, `MAX_USER_REVIEWS` (200) of them by one user, with texts of 64 KiB each (`400 bad_body`), 16 MiB together and 2 MiB by one user (`409 review_limit`); one deadline per request for all its jj jobs (`REQUEST_TIMEOUTS` = 2 × `revset_timeout`, `threads::Budget`, also used by Evolution and interdiffs); at most `MAX_REQUEST_STACKS` (64) revision stacks loaded per request beside the positioned revision's and landed groups'; `MAX_LINE_MAPS` (4096) line maps per request, computed in jobs (`Snapshot::map_lines`) that keep at most `TEXT_CACHE_BYTES` (32 MiB) of texts. `addressed_in` is left out when the budget ran out before it was found; opening a thread searches the newest 64 revisions. An unreadable revision stack positions threads `anchor_lost` there instead of failing.
  - Blame (`Snapshot::line_origin`) checks every version it would read (the parents of the commits of `base..commit` that touched the path) against `max_diff_side_bytes` and anchors to the commented change when one is over; a symlink or submodule is attributed to the newest commit of the range that touched the path.
  - Evolution: `merged` only when a group with `merged_op_seq <=` the revision's `op_seq` holds the change; revisions older than the newest 64, or than those that fill `MAX_CELLS` (20,000), are `available: false`, and the matrix has no column for them. A change whose commit the target has, such as from another proposal, is `merged` too. Interdiff: `rebase_only` by tree-ID comparison after `rebase_to_dest_parent` (never by a possibly truncated diff); at most `MAX_INTERDIFF_DIFFS` (100) diffs, the rest (or those past the deadline) have no diff and `ProposalInterdiff.truncated` is set.

**P7 — `shl pr` CLI** (`crates/shelter-cli/src/proposal.rs`, `visible_alias = "pr"`).
- A tracked proposal is `pr-N@<remote>` in jj's view, and nothing else (`remotes::tracked_proposals`); fetch asks for them, imports them per G3, and untracks the ones the server omits. Their commits stay unless the proposal was merged. Commits of updated and merged proposals follow the server as those of bookmarks do, also below local work; the merged groups say where squashed changes landed (`fetch::Landed`).
- `push.rs`'s safety checks, `server_present_commits`, `plan_push`, `send`, and pending packs take generic `(RefKind, name, before, after)` updates, shared by `shl push` and `shl pr`.
- `client.rs` gains JSON REST calls with the same credentials.
- Smart resolution (Section 2, rules 1–5) as revsets; `list`, `view [--web]`, `fetch`, `checkout [--group]`, `untrack`; `--dry-run` everywhere a push happens.
- `docs/cli.md` documents the commands.
- Implemented (P7a, protocol only): `fetch.rs` (`FetchScope.proposals`, `BookmarkScope::None`, `import_proposals`), `push.rs` (`RefUpdate`, `PushOptions`, `validate_heads`, `prepare`, `push_refs`, `record_remote_refs`, `upload_head`), `proposal.rs` (`shl proposal fetch|untrack`, updates), end-to-end tests against a protocol mock in `crates/shelter-cli/tests/proposals.rs`. Fetch also records a rewrite when a deleted proposal's commit reappears on a bookmark fetched in the same operation (rebase-merge), so local descendants follow it. A tracked `pr-N@<remote>` is an untracked remote bookmark, which jj's `builtin_immutable_heads()` makes immutable; P7b's default config fixes that.
- Implemented (P7b, `shl pr`): `client.rs` gains JSON REST calls under `<server>/api/v1/projects/{owner}/{name}/proposals` with the remote's credentials (`proposals`, which reads every page, `proposal`, `create_proposal`, `patch_proposal`, `set_proposal_cut`; JSON `{code, message}` errors (`shelter_proto::rest::RestError`) become `ServerError`s). The request and response types are `shelter_proto::rest`'s: the fields clients read, typed state/kind enums, and server strings as `Text` (control characters stripped); `src/tests/rest_wire.rs` checks them against the server's DTOs. `proposal.rs`: `shl pr [NUMBER]` resolves Section 2's rules over the tracked `pr-N@<remote>` heads (rule 1: the head's change is the target's; rule 2: it is in `trunk()..TARGET`; `--new` skips both; several → error), updates via `update_proposal` then `PATCH` (`-t`/`-m`/`--draft`) and `PUT cuts` (`--cut`) and prints the revision from a `GET`; creates by running the push checks and signing (`prepare_updates`), `upload_head`, `POST proposals` with `packs`, then records and tracks `pr-N@<remote>` and clears the pending packs. `-b` pushes the bookmark when it differs from `name@remote`, then creates a proposal unless an open/draft one exists for it. `list [--mine] [--state]`, `view [N] [--web]`, `checkout N [--group G]` (fetches and tracks an untracked open anonymous proposal first, then `jj new` on the group tip or head). `--dry-run` sends no pushes, uploads, or REST writes; `--web` prints `<server>/<owner>/<name>/proposals/<n>` (no browser dependency). `main.rs` registers a default config layer redefining `builtin_immutable_heads()` as `trunk() | tags() | untracked_remote_bookmarks(~regex:"^pr-[1-9][0-9]*$")`, which user config still overrides. Server: `GET proposals?author=@me` (`shelter_proto::rest::AUTHOR_CALLER`) resolves to the caller (for `--mine`). Tests: the REST mock in `crates/shelter-cli/tests/proposals.rs` (create, rules 1/2/4, `--new`, `-b`, list/view, `checkout --group`, dry run, mutability of tracked proposals). Documented in [docs/cli.md](../docs/cli.md#proposals).
- Implemented (P7c, review fixes): the stack base is the target bookmark as last fetched, `remote_bookmarks(exact:<--to or default bookmark>, exact:<remote>)` (not `trunk()`, which only knows `origin`/`upstream`), for resolution, title/body, counts and `view`. Resolution (decided, conservative): rule 1 is "a tracked head's change has a visible commit at or after the target (`TARGET::`)": the target itself first, else the descendant, which becomes the new head (`TARGET` inside the proposal, e.g. after amending a lower change, updates `#N` to the rebased head instead of opening a duplicate); then rule 2 over `base..TARGET`; several at one rule → error; an empty stack resolves to nothing. `shl pr -b` classifies the bookmark like `shl push -b` (`push::named_bookmark_update`: untracked/conflicted remote bookmark refused with jj's hint) and refuses `-b` equal to the target bookmark before pushing. Create exports only `pr-N`; after a create, local failures keep "Created proposal #N" and hint `shl pr fetch N`; before every non-`--new` create and after a create with no answer (transport error, timeout, garbled body), an open/draft anonymous proposal of `@me` into the same bookmark with the same `head_commit_id` (and not tracked here) is tracked instead of opening another; `unknown_pack`/`missing_object` on create forgets the named pending uploads and re-uploads once. `proposals.toml` is loaded, modified and saved under `lock_refs` everywhere. `untrack` never abandons commits other visible heads reach. `--group N` and `view` number the unmerged groups (1 = next to merge). REST DTO strings and server error messages are stripped of C0/C1 controls except newline and tab. Every proposal command but `untrack` requires the `proposals` capability (`shelter_proto::http::CAPABILITY_PROPOSALS`); a plain `shl fetch` against a server without it neither requests nor untracks tracked proposals (warning). Fetch skips (with a warning) server bookmarks reserved by `shelter_proto::refs::is_reserved_bookmark_name` (`pr-N`, `pr-N/...`), and `shl push` refuses them. The test mock now validates pack IDs, accepts empty `packs`, sends `revision: null`, reserves `pr-N` and `pr-N/...` exactly, and simulates lost create responses, merged groups and servers without the capability.

---

## Open Questions

1. ~~**Signing (`trunk_merge_changes_signed`):**~~ Decided and implemented (`src/server/server_signing.rs`): a server-side rebase or squash signs a rewritten commit with the server's key when every commit it replaces counted as signed, and that signature counts only while the signers of the replaced commits do ([the plan](wiki-and-links-plan.md#k1-sign-the-commits-shelter-writes)). Fast-forwarded commits keep their signatures. A project that requires signed changes and turns `trunk_merge_server_signed` off accepts only users' registered keys, and a merge that would rewrite a landed commit fails there with `409 signature_required`.
2. ~~**CLI create prompt:**~~ Decided: without `-t`, the title is the oldest change's first description line and the body the rest of a single change's description (Section 2); no `$EDITOR` template.
