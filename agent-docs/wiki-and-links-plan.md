# Plan: Linked Proposals, Server Signing, Embedded Subprojects, and the Wiki

Status: K1, L1 to L4, S1 to S4, R1, and W1 are implemented, X1 has its experiment and design, and the rest is planned. It builds [linked-proposals.md](linked-proposals.md) and [embedded-subprojects.md](embedded-subprojects.md), which hold the design and its reasons. Server signing has its design here, in K1. All of it comes after the MVP, which is finished.

## Order

```mermaid
flowchart LR
  L1[L1 Links] --> L2[L2 Merge gate] --> L3[L3 Card and CLI] --> L4[L4 Merge a set]
  S1[S1 Paths] --> S2[S2 Lifecycle] --> S3[S3 Roles and rules] --> S4[S4 Shared proposals]
  S4 --> R1[R1 Release pins]
  R1 --> W1[W1 Reader]
  W1 --> W2[W2 Editor]
  W1 --> W3[W3 Search]
  K1[K1 Server signing] --> W2
  L4 --> X1[X1 Combined checks]
```

- The **L** steps, the **S** steps, and **K1** don't depend on each other, so two people can work at once. L2 and K1 both change the merge gates and `merge.rs`, so do those one after the other. S4 changes creation and lookup in `proposals/service.rs`.
- K1 is useful without the wiki, because it lets projects that require signatures rebase and squash.
- Each step leaves the app working and can merge by itself. Nothing shows in the UI before L3, S4, and W1.
- The first useful release of links is L1 to L3. The first useful wiki is S1 to W1, edited with the CLI.

## Facts from the code that shape the plan

| Fact | Consequence |
| --- | --- |
| `projects::reconcile` rebuilds missing `projects` rows from storage at startup, and storage has no parent. | The path is the source of truth. `parent_id` is derived from `owner/parent+slug`, never set independently. |
| Reconciliation inserts a row for every stored project. | Deleting a parent must delete its subprojects' stored repositories in the same transaction. Deleting only their rows would bring them back at the next start as projects without an owner. |
| `next_work_item_scoped_id` takes numbers from the `work_item_numbers` table, not from a constraint. | A subproject takes its numbers from its parent's sequence and keeps its own `work_items`. The proposal service, indexer, and merge code keep treating it as a normal project. |
| `check_trunk` protects only the default bookmark. | Pinned bookmarks need the same check (R1). |
| `push::publish` with `Authority::Server` skips the trunk rules. | The web editor's direct commit must check them itself (W2). |
| The server signs the commits it writes for users (K1). | The web editor (W2) signs its commits the same way. |
| A published release never changes. | Its wiki pin is the one exception, because releases published before the wiki have none (R1). |

## Linked proposals

### L1: Links

Implemented: `src/server/proposals/links.rs`, with tests in `src/tests/proposals_links.rs`.

- Entity `proposal_link`: `from_proposal_id`, `to_proposal_id` (both cascade), `kind` (`ProposalLinkKind`: `depends_on | related`), `created_by_id` (set null), `created_at`. The primary key is the pair. Register it in `db::sync_schema` and add it to [database-schemas.md](database-schemas.md).
- New module `src/server/proposals/links.rs`: `add`, `remove`, and `list` in both directions.
- The caller must be the author of the `from` proposal or maintain its project. A merged or closed `from` proposal takes no changes.
- `add` checks for a cycle with a recursive query over `depends_on` links, in one immediate write transaction with the insert. Two opposite links added at once can't both succeed.
- `add` and `remove` hold the `from` project's `indexer::lock`, so a link can't appear in the middle of a merge.
- References parse as `owner/name#N` or `#N`. New events `link_added` and `link_removed` go on the `from` proposal's timeline.
- REST: `GET` and `POST proposals/{n}/links`, `DELETE proposals/{n}/links/{owner}/{name}/{m}`, with the same operations as RPCs. The wire types go in `shelter_proto::rest`, checked by `src/tests/rest_wire.rs`.
- Every change calls `Live::touch` for both projects.

**Done when** tests cover both directions, permissions, self-links, duplicates, a cycle of three, two opposite links added concurrently, and deletion of the linked project, which removes the link.

### L2: Merge gate

Implemented: `stack::DependencyGate`, with tests in `src/tests/proposals_links.rs`.

- `MergeGates` gains `dependencies`: the unmerged `depends_on` targets with their state. Any of them blocks every merge group of the dependent proposal.
- `service::evaluate` loads the links, so the page, REST, `preview`, and `merge` all apply the same gate. `409 not_mergeable` already carries the gate report.
- When a proposal merges or closes, `Live::touch` also runs for the projects of its dependents.
- The "Ready to merge" filter respects the gate. Load the links of a whole list page in one query.

**Done when** tests cover open, merged, and closed dependencies, a partially merged dependency (still blocking), and removing the link to unblock.

### L3: Card and CLI

Implemented: `src/components/proposals/linked-proposals.tsx` and `crates/shelter-cli/src/proposal.rs`, with tests in `crates/shelter-cli/tests/proposals.rs`.

- A **Linked proposals** card in the sidebar of the Conversation tab: title, project, state, and checks, with dependencies first, then dependents, then related ones. Those who may edit links get an add field and a remove action.
- The merge checklist gains a row for dependencies that links to the ones still open.
- There is no separate page for a set.
- `shl pr --depends-on REF` and `--related REF`, both repeatable, on create and update. `shl pr view` lists the links. When creating the proposal works but a link fails, the CLI prints the proposal's number and exits with an error.
- Document the flags in `docs/cli.md` and the REST calls in [proposals.md](proposals.md).

**Done when** the card is checked in the browser as [visual-checks.md](visual-checks.md) describes, with no links, one link, ten links, and long titles, and a CLI test links proposals of two projects.

### L4: Merge a set

Implemented: `links::plan`, `links::merge_set`, and `src/components/proposals/merge-set.tsx`, with tests in `src/tests/proposals_merge_set.rs`. When the first merge fails, nothing has merged, so the call fails with that merge's error instead of returning a result.

- `links::plan` returns the unmerged dependencies in merge order, each with its head commit and gate report. It evaluates each gate as if the proposals before it had merged.
- `links::merge_set` takes the proposals and the head commits the user confirmed. If the set or a head has changed, it returns `409 stale_state` before merging anything.
- It then calls the existing merge for one proposal at a time, landing all groups with the `rebase` strategy. It never holds two project locks at once.
- It stops at the first failure and returns what merged, what failed and why, and what wasn't tried. A proposal can pass the plan and still conflict when an earlier one in the set changed the same bookmark.
- The dialog lists the order, says that merged proposals stay merged after a failure, and shows the partial result.

**Done when** tests cover a chain, a diamond, a missing role in one project, a push between plan and merge, and a conflict in the middle.

## Server signing

### K1: Sign the commits Shelter writes

Implemented: `src/server/server_signing.rs`, with tests in `src/tests/server_signing.rs`.

Shelter signs the commits it writes for a signed-in user with a key of its own. It never takes a user's private key. A user's signature proves that the key's holder signed that exact commit. Shelter's signature proves only that this server wrote the commit for that account, so the UI says **Signed by Shelter for nea**. The server's records say whose work the commit is, and they decide whether the signature counts.

**What gets signed**

| Commit | Signed when |
| --- | --- |
| Web edit, or the first commit of a new project | Always |
| Rebased by a merge, including commits that stay in the proposal | The original was verified under the project's rules |
| Squashed by a merge | Every original was verified under the project's rules |

Other rewritten commits stay unsigned, even when the project doesn't require signatures. Otherwise a merge would turn unsigned work into signed work.

**When Shelter's signature counts**

A signature by an unrevoked server key counts only while all of this holds:

- The commit has a record in `server_signatures`, in any project, because a commit can be pushed to other projects. Without a record nobody knows whose work it is, so it is unverified.
- Everyone who had signed one of the commits it replaced still has that key registered and isn't banned.
- Work that Shelter wrote itself (a web edit, a first commit) has no such signer. For it, the user it was written for exists and isn't banned.

Rewriting a commit again carries these people along, so the rule follows those whose work it is, not those who merged it. A squash needs it to hold for every commit it replaced. If a commit has records in several projects, all of them must hold. Unbanning the user or registering the key again makes the commits count again.

The rule applies to commits that land, by a merge or a push to trunk. Commits already on trunk block nothing. The project's setting applies on top.

Only the server writes records, so a push can't add or change one. Deleting a project deletes its records. A commit that was re-signed there and proposed elsewhere becomes unverified, unless another project has a record of it too, and must be signed again.

**Setting**

- `projects` gains `trunk_merge_server_signed`, on by default for new and existing projects. The form shows it under "Require signed changes" as **Accept Shelter's signature** or **User keys only**.
- With **User keys only**, Shelter's signature counts as unverified. A merge that rewrites landed commits still returns `409 signature_required`, and the wiki has no web editor. The commits show "signed by Shelter for nea, not accepted here", without a check mark, and the merge card links to the changes that block the merge.

**Key**

- An ed25519 key in the data directory, created on first start with `key_file::load_or_create`, as for the Nix cache.
- Table `server_signing_keys`: `fingerprint`, `public_key`, `created_at`, `retired_at`, `revoked_at`. A retired key signs nothing new, but its old signatures stay valid. The signatures of a revoked key become unverified.
- One key is current, the one that isn't retired. The server retires every other key when it starts. Merges, previews, and the first commit of a project refuse to work with a key that was replaced while the server ran.
- A server command replaces the key, and can revoke the old one after a leak. It always generates a new key.
- Users can't register a server key as their own, and the server refuses to start with a key that a user registered.
- An endpoint and the docs give the public keys, so that people can verify the commits locally. `docs/operations.md` covers backup and replacement.

**Code**

- jj can sign only with its own signing backends, so `ShelterBackend::write_commit` signs with the key that the running job holds (`job::sign_with`). A signature is part of the commit ID, and the next commit names that ID as its parent, so commits must be signed while the merge rewrites them, not afterwards.
- `KeyRing::load` also loads the server keys, and finds that one of them made a signature. `server_signing::settle` then decides whether it counts. The merge gate, merge, preview, `check_trunk`, and the commit views all go through it. It reads the records of a set of commits in one query.
- Table `server_signatures`, keyed by project and commit: the user the commit was signed for, and whose work it is, as user IDs with the fingerprint of the key they signed with. Write it before publishing. The views show the current usernames of these users. When only another project has a record, which may be private, they say just "Signed by Shelter", also after a merge has signed the commit again.
- `merge.rs` drops the `signature_required` refusal when the setting accepts the server's signature. A preview runs the same checks but signs nothing.

**Done when** tests cover rebase, squash, and a partial merge whose remaining group then merges; one unsigned original among signed ones; both settings, for merges and for pushes to trunk; an original signer who is banned or removes their key, before and after the commit is signed again, here and in another project; a missing record; a retired and a revoked key; and registering the server's key as a user. `git verify-commit` must accept a signed commit with the published key.

### Later: signing with a passkey

OpenSSH has a signature format for WebAuthn keys, so a user could approve a web edit with their own passkey. This needs an experiment first: whether the `ssh-key` crate, jj, and Git verify that format, and how to sign the several commits of one merge with one approval. It isn't part of this plan.

## Embedded subprojects

### S1: Paths

- `shelter_proto::http`: `is_valid_project_path` accepts one `+slug` after the name. `is_valid_project_segment` stays as it is, so owners and new project names still refuse `+`. A helper splits a path into the parent path and the slug.
- A slug is 1 to 32 characters of `[a-z0-9-]` and starts with a letter. `SubprojectKind` maps the slug `wiki` to its kind; any other slug is refused at creation.
- Update §2.9 of `docs/protocol/specification.md` and `conformance/names.json`.
- Creating a project through the protocol, moving a project to a `+` path, and moving a subproject by itself are refused.

**Done when** the conformance tests pass, and route tests show that `nea/shelter+wiki` survives `href!`, `projectHref`, REST, and Git HTTP (`…+wiki.git`), whether or not the `+` arrives as `%2B`.

### S2: Lifecycle

- `projects.parent_id`: nullable and indexed. `from_info` callers fill it by looking up the parent path. `reconcile` inserts parents before subprojects and corrects a wrong `parent_id`.
- **Create:** an internal `subprojects::create`. The storage insert requires that the parent exists, in the same statement.
- **Move:** `Storage::update_project` moves the subprojects' paths in the same transaction, and `Registry::update` drops all of them from its cache. If any new path is taken, nothing moves.
- **Delete:** `delete_project` and `delete_due` also delete the subprojects' records and assets in their transaction and return every deleted ID, so that the caches, the `projects` rows, and the jj directories go too. Delete the rows explicitly rather than relying on a cascade, because an existing SQLite table may get the new column without its foreign key.
- A maintainer can delete a wiki by itself. It uses the same seven-day delay as a project.
- `all_projects`, profiles, and the protocol's project list leave subprojects out. The storage listing used by `reconcile` keeps them.

**Done when** tests cover move, a move onto a taken path, immediate and scheduled deletion, a cancelled deletion, and `reconcile` after each of them and after a crash between the storage write and the row. No case may leave a subproject without its parent.

### S3: Roles and rules

- `projects::role_of` and `maintainer_ids` resolve a subproject to its parent. Push, REST, and RPC checks all go through these two. `settings::deletable_project`, which S2 added so that a maintainer of the parent can delete the wiki, then becomes `authorized_project` again.
- A new `projects::merge_rules` gives the parent's `trunk_merge_*` and `trunk_moved_by_admin_push`, with required checks turned off for a wiki. `MergeSettings::of`, `push_context`, and `web_index` use it instead of reading the row.
- `queue_trunk` and `queue_proposal` skip wikis.

**Done when** each role of the parent is tested against push, merge, and proposal edits in the wiki, including a role that is removed later.

### S4: Shared proposals

- `next_work_item_scoped_id` resolves a subproject to its parent. Its `max(scoped_id)` must cover the whole family. The startup backfill in `sync_schema` must not create a separate sequence for a subproject.
- `issue_ids` looks up `closes` in the parent, because a wiki has no issues of its own.
- `subprojects::locate(parent, number)` finds the repository of proposal `#N`. The web pages under `/{owner}/{project}/proposals/{number}` use it and pass the real path to the existing RPCs, while links keep the parent's URL. Check every `projectHref` that ends in `/proposals/[number]`, including personal lists, profiles, issues, compare, and the command palette.
- The proposal list, its counts, authors, and the header count cover the family. `ProposalFilter` gains `repo`, and `ProposalSummary` gains the subproject's name for the tag. The page has the filter **All / Code / Wiki**, hidden when there is no subproject.
- REST for `nea/shelter/proposals/N` stays limited to that repository. When `#N` belongs to the wiki, the `404` names `nea/shelter+wiki`, so that `shl pr N` can say where to run it.
- `/{owner}/{project}+wiki` redirects to the Wiki tab. Its `code`, `changes`, and `compare` pages work under the parent's header, because proposals link to them. Its other sections redirect to the parent's.
- An open page of the parent must also refresh when the wiki changes, so `Live::touch` on a subproject touches the parent too.

**Done when** tests cover concurrent creation in the parent and the wiki without a duplicate number, a wiki proposal that closes a parent's issue, and filtered paging. Check the list and a wiki proposal's five tabs in the browser.

## Release pins

### R1: Pins and protection

- Entity `release_subproject_pin` as in the design. Its commit is pinned in the wiki against pruning.
- Draft releases keep the choice as JSON, the way `releases.packages` does.
- **Publishing** (`releases::save`): create the wiki bookmark, or adopt it if it exists, before the release row. Then write the row and the pin in one transaction. A failure in between leaves an unused bookmark that a retry adopts, like the tag today.
- A tag that can't be a bookmark (`pr-N`) needs an explicit choice.
- A maintainer can set or change the pin of a published release. This covers releases older than the wiki. Update the module documentation of `releases.rs`, which says that a published release never changes.
- `PushContext` gains the pinned bookmarks, and `check_trunk` applies the same rules to each of them. Nobody can delete a pinned bookmark, by push or with `delete_bookmark` in a merge.
- The release form gains a **Wiki version** field, hidden when the project has no wiki.

**Done when** tests cover publishing twice, failure after the bookmark, both pin kinds, a contributor's push to a pinned bookmark (refused), a proposal to it (allowed), and pruning.

## Wiki

### W1: Set up and read

- **Set up wiki** on the empty Wiki tab, for maintainers. It creates the subproject and a first commit with `README.md`, using the code behind `first_commit`. If the commit fails, the wiki exists without pages and the tab offers to add the first one.
- Routes `/{owner}/{project}/wiki` and `/wiki/[version]/[...page]`. A version is `latest`, `trunk`, a release tag, or a change ID, tried in that order. `/wiki` opens the latest release's pin, or trunk without one.
- The page tree uses `browse_files`. `README.md` is a folder's page. The body uses `Markdown`, with links between pages that keep the version and refuse to leave the repository.
- Add `wiki` to `SECTIONS`, the navigation, the prefetch list, and the command palette. Non-maintainers don't see the tab until a wiki exists.
- `shl clone` of the parent mentions the wiki. `shl clone nea/shelter+wiki` creates `shelter-wiki`.

**Done when** these are checked in the browser: no wiki, no pages, no release, a missing page in an older version, a broken link, a conflicted file, a deep tree, and a phone-width screen.

### W2: Edit

- `wiki::commit_page` writes one file onto a given parent commit in a jj job, packs it, and ingests it. The author is the user.
- **Propose edit** passes that commit to `service::create` as an anonymous source. "Add to #N" puts the new commit on top of the user's open proposal and moves its `pr-N`.
- **Commit** compares and swaps the bookmark from the commit the editor opened. It checks the direct-push rules itself. If the bookmark moved, it returns `409 stale_state`, and the editor keeps the text and offers to propose it instead.
- Shelter signs the commit (K1). When the project requires signed changes and accepts user keys only, the page shows the CLI steps instead of the editor.
- The editor uses `MarkdownEditor` with `variant="document"`, plus the Side by side mode. The preview uses the page's own renderer.
- It can edit pages and add new ones. Renaming, deleting, and uploading images stay with the CLI.

**Done when** tests cover each way to save, a bookmark that moved, a path outside the repository, a non-Markdown path, an unchanged page, and a contributor calling the commit RPC directly.

### W3: Search

- Search page titles, headings, and text of the version being read. Read the Markdown files of that commit under fixed limits on files and bytes, and cache the extracted text by commit. Say so when a limit cut the search short.
- Wiki pages also appear in the command palette.
- Measure it on a wiki of 500 pages before considering an index.

## X1: Combined checks

Done: [combined-checks.md](combined-checks.md) has the experiment, the answers, the design with its steps, and the decisions to make before building it.

Start with an experiment, not a feature. Run `nix flake check --override-input` for `web` against a proposed `api`, both hosted on Shelter, inside the existing sandbox. It must answer:

1. Can `ci_dependencies` hand the linked project's tree to the sandbox as a bundle, without network access to Shelter?
2. How does a flake input name a Shelter project, and does `ci_lock_pins` need a second kind of pin?
3. Who updates `flake.lock` after the dependency merges, and what re-checks the result?

Write a design from the answers before building it.

## Checks for every step

- `node scripts/treat.mjs fmt --check`, `npm run check`, and `cargo test --workspace`
- Start the server on a copy of an existing `shelter-data` after every schema change
- [visual-checks.md](visual-checks.md) for every changed page
- Update the design document when the implementation differs from it
