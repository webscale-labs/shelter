# Project Read APIs (plan)

Status: P and M0–M5 are implemented (`src/server/repo/`: `ShelterBackend`, the per-project jj repository with operation mirroring and `at_op`, `Snapshot`'s revisions, files, diffs, and conflicts; `src/server/flake.rs`, the static flake read; the RPCs, the REST API, and the Overview, Code (with its Changes rail and a change's page), and Flake sections; see [code-page.md](code-page.md)); the later items are planned. This document is the plan for the read side of hosted projects: refs, revisions, commits, files, diffs, conflicts, and `flake.nix` data, for Shelter's own code (proposals, merge checks, pages) and for the web UI.

## Decisions

| Topic | Decision |
| --- | --- |
| jj semantics | The server depends on `jj-lib` (`=0.44.0`, the CLI's pin). Diffs, tree merges, conflict materialization, revsets, change-ID resolution, and rebases come from jj itself, not from ports. What bounds them is ours (`merges.rs`, below). The proposal design needs `jj-lib` too. |
| Flake data | F1 only: a static read of `flake.lock` and the literal parts of `flake.nix`. Evaluation (F2) waits for the planned sandbox. |
| HTTP surface | The protocol moves from `/api/v1` to `/api/shelter/v1`, and the JSON REST API takes `/api/v1`. The protocol and the REST API version separately. |
| Reads at an older operation | Only in tests (`Registry::snapshot_at`). Not exposed through RPCs, REST, or the UI. |
| Rename detection | Later. Until then a move shows as a deletion plus an addition. |

## What exists today

- `Project` (`src/server/project.rs`) indexes every live object (`(kind, id)` → pack location) and reads them through `read_payload` (public) and `read_tree` (private). Both are cached in `Caches`.
- `CommitGraph` (`src/server/graph.rs`) holds every commit decoded (`pb::Commit`) with generation numbers. It serves fetch negotiation and stays as it is.
- `pb::Commit.root_tree` is jj's `Merge<TreeId>`, with `conflict_labels` and `change_id`. Ref targets in `pb::View` are merges too. `Project::read_op(seq)` gives the view of any stored operation.
- `shelter_proto::git` decodes raw Git commits and trees the way jj's Git backend does. `shelter-proto` stays independent of `jj-lib`.
- The UI is ready for the data: `DiffView` wants a unified `patch` per file and a status `added | modified | deleted | renamed | binary`; `ConflictView` takes the `ConflictFileView` of the reads with `resolved` regions and `conflict` regions of `sides`/`bases`. The `files`, `flake`, and `proposals` sections are stubs.
- `projects.trunk_merge_no_conflicts`, `trunk_merge_changes_signed`, and `proposals.source_ref`/`to_bookmark` need conflict, signature, and range queries.

## Architecture

```mermaid
flowchart TB
  subgraph store["Shelter storage (authoritative)"]
    P[Project: object index, packs, op log]
  end
  subgraph jj["Per-project jj repo (derived cache)"]
    B[ShelterBackend: jj Backend over Project]
    R[ReadonlyRepo: simple op store, default index]
  end
  P --> B --> R
  R --> S[Snapshot: src/server/repo/]
  S --> RPC[Treat RPCs: web UI]
  S --> REST["/api/v1"]
  S --> INT[proposals, merge checks, flake, overview]
```

### `ShelterBackend` (`src/server/repo/backend.rs`)

A `jj_lib::backend::Backend` over one `Project`:

- `read_commit`: converts the graph's `pb::Commit` to `backend::Commit` (parents, `Merge<TreeId>` root tree, conflict labels, change ID, description, signatures). `secure_sig` comes from the raw commit payload (`read_payload`), because `pb::Commit` keeps only `signed: bool`.
- `read_tree`: `shelter_proto::git::decode_tree`, re-sorted from Git order into jj's path order.
- `read_file` / `read_symlink`: `read_payload` behind an `AsyncRead`.
- `root_commit_id`, `empty_tree_id`, ID and change-ID lengths: from the project's `ObjectFormat`.
- Writes (`write_file`, `write_symlink`, `write_tree`, `write_commit`): jj writes merged trees and files while it resolves, and rebased commits when the proposal code simulates a land. They go to a bounded in-memory scratch store keyed by the Git object ID of their encoding. Only a server merge publishes the ones its result needs (`proposals/merge.rs`). This needs Git encoders (`encode_tree`, `encode_commit` with the `jj:trees`, `jj:conflict-labels`, and `change-id` headers) in `shelter_proto::git`, next to the decoders.
- `get_copy_records`: empty until rename detection.
- Copies (`read_copy`, `write_copy`, `get_related_copies`): unsupported, as in jj's Git backend.

### Per-project jj repo (`src/server/repo/jj_repo.rs`)

- A `ReadonlyRepo` per project in `<data>/jj/<project id>/`: `ShelterBackend`, jj's `SimpleOpStore`, `SimpleOpHeadsStore`, `DefaultIndexStore`, and `DefaultSubmoduleStore`. The directory is a cache: deleting it loses nothing, and the next read rebuilds it, as does a read that can't open it (jj writes some files without a sync, so a power loss can damage them). With S3 storage it stays on the local data directory, like the SQLite database.
- Operation mirroring: a Shelter operation becomes a jj operation whose view holds the bookmarks and tags (`RefTarget` merges) and whose heads are their added terms plus those of the proposal refs (`View.proposals`, which are not jj refs, so `refs()` doesn't list them). Every commit of the project's graph is indexed first, so commits no ref reaches are hidden commits, also at older operations. Its metadata attribute (`OperationMetadata::attributes`) `shelter.op_seq` maps it back to the Shelter operation. The current operation is mirrored on the first read after a push. An older one is mirrored on demand when the internal API asks for it.
- An operation that drops commits (`prune`) leaves the jj index listing commits the project no longer has. The next read finds them missing and clears and rebuilds the cache directory. Compaction drops no commits.
- A small per-project LRU of loaded repos, keyed by `op_seq`.
- `UserSettings` is built in: user name `Shelter`, email `shelter@invalid`, default merge options, no signing.
- Indexing and revset evaluation are synchronous. They run as jobs on blocking threads (`src/server/repo/job.rs`, not `treat::blocking`, which serves Treat's call wrappers): within a process-wide and a per-project limit, with the caller's tracing span, a deadline and a cancel flag that backend reads and revset rows check, and a scratch session for jj's writes within one process-wide budget. Where jj still merges the parents of a commit itself, it recurses over their several common ancestors, so a job of a project with more than 256 merges in a row (`CommitGraph::merge_depth`) runs on a thread whose stack fits that recursion.
- Merges are bounded by counting (`src/server/repo/merges.rs`), since jj checks no deadline while it merges. All code of the server that merges commits calls that module, never `jj_lib::rewrite`: `parent_tree` (diffs, line counts, the old side of threads), `merge_commit_trees`, `merge_terms`, `rebase` and `rebase_to_dest_parent` (interdiffs, evolution, merges and their previews). It finds the terms of a merge itself, in jj's order but with each common ancestor merged once, and counts its steps (`max_merge_steps`) and the terms (`max_merge_terms`). The backend counts the bytes jj reads for a merge or diff (`job::count_reads`, `max_merge_path_bytes`, `max_merge_bytes`) and, before jj compares the versions of a file, the steps that takes (`src/server/repo/lines.rs`, `max_line_steps`), which is also checked before each line diff, blame and conflict view. Past a limit the result is `TooComplex`, `422 too_complex`. It depends on the commits only, so `Memoized` keeps it (as `DiffView.too_complex`, not as an error); waiting too long for one of the `large_merges` permits, or finding the scratch budget taken, is `503 merges_busy` (`job::Busy`), which passes and is not kept. A read whose arguments have a date (`author_date(…)`, `committer_date(…)`) isn't kept either, as the date can be relative to now.
- jj's own revset filters `diff_lines()`, `empty()` and `files()` would merge parents inside jj. `snapshot::parse` replaces them (`merges::guard`) with filters that do the same through that module. New filters of jj that merge need the same. A filter can't answer with an error, so it ends the job with one (`job::fail`).
- A conflict of many sides makes every listing, diff and merge of its tree that many times as large, in memory too. Code that lists, diffs or merges a tree that may be conflicted calls `merges::check_width` first, which costs nothing up to 32 terms.

### `Snapshot` (`src/server/repo/`)

The API the rest of Shelter uses. A snapshot pins one Shelter operation, so every query in a request sees one view.

```rust
impl Registry {
    /// The current operation.
    pub async fn snapshot(&self, path: &ProjectPath) -> ApiResult<Snapshot>;
    /// The operation `seq`; test-only.
    #[cfg(test)]
    pub async fn snapshot_at(&self, path: &ProjectPath, seq: u64) -> ApiResult<Snapshot>;
}

impl Snapshot {
    fn op_seq(&self) -> u64;
    fn repo(&self) -> &Arc<ReadonlyRepo>;            // for code that needs jj directly (proposals)

    // refs and revisions
    fn refs(&self) -> Refs;                           // bookmarks and tags, conflicted targets kept as merges
    async fn resolve(&self, rev: &str) -> Result<CommitId, ResolveError>;
        // a revset that must yield one commit; errors: NotFound, Ambiguous, Divergent, ConflictedRef, TooMany
    async fn evaluate(&self, revset: &str, offset: usize, limit: usize) -> Result<Page<CommitInfo>, ResolveError>;
    async fn log(&self, revset: &str, file: Option<&RepoPath>, offset: usize, limit: usize) -> Result<LogRead, ResolveError>;
        // a page as `evaluate` reads it, narrowed to the commits that change `file` or a path below it,
        // and the revset's size (`count`) when it is cheap to count, in the same traversal
    async fn commit(&self, id: &CommitId) -> ApiResult<CommitInfo>; // with shortest unique change/commit prefixes

    // files
    async fn tree(&self, commit: &CommitId, dir: &RepoPath) -> ApiResult<Vec<MergedEntry>>;
    async fn read_path(&self, commit: &CommitId, path: &RepoPath, cap: Option<usize>) -> ApiResult<PathRead>;
        // a directory's entries (at most `max_dir_entries`, `truncated`) or a file's first `cap` bytes

    // diffs
    async fn commit_diff(&self, commit: &CommitId) -> ApiResult<TreeDiff>;   // limits from `Limits`
    async fn compare(&self, from: &CommitId, to: &CommitId) -> ApiResult<TreeDiff>;
    async fn diff_stats(&self, commits: &[CommitId], from: &CommitId, to: &CommitId) -> ApiResult<DiffStats>;
        // line counts only (no patches, file entries, or conflict regions): from→to, then each
        // commit against its parents, in one job under one deadline; `None` past it

    // conflicts (src/server/repo/conflicts.rs)
    async fn conflicted_paths(&self, commit: &CommitId) -> ApiResult<ConflictedPaths>; // `truncated`
    async fn conflict_file(&self, commit: &CommitId, path: &RepoPath) -> ApiResult<Option<ConflictFileData>>;
        // None for an absent, resolved, or directory path; regions capped, `truncated`
    async fn conflicted_commits(&self, revset: &str, limit: usize) -> Result<Vec<CommitId>, ResolveError>;
        // (revset) & conflicts(), at most `limit`, within the revset timeout

    // flake (F1): not a `Snapshot` method; `reads::flake` reads both files with `read_path`
    // and parses them with the pure `src/server/flake.rs`.
}
```

### Semantics (all from jj)

- **Revisions**: jj's revset language and symbol resolution (bookmarks, tags, commit-ID and change-ID prefixes), with shortest prefixes from `IdPrefixContext`. A revision that is a full commit ID always means that commit; within a longer revset refs come first, so code writes `commit_id(…)`. Visibility is the view's heads, as in jj. `trunk()` is not a `jj-lib` builtin: Shelter defines it in its `RevsetAliasesMap` as `latest(bookmarks(exact:<default bookmark>) | root())`, next to jj-cli's aliases that need no working copy (`immutable_heads()`, `immutable()`, `mutable()`, `visible()`, `hidden()`). jj parses, resolves, optimizes and evaluates revsets recursively, on job threads with ordinary stacks, so every revset or revision from a client (RPCs, REST, shared `?revset=` links) passes `snapshot::parse`, which refuses one longer than 16 KiB or nested deeper than 100 levels (`bad_revset`) before jj sees it. The depth is counted without parsing: per parenthesis level, the most operators of one union term or argument plus its deepest group, plus the depth of the balanced tree jj makes of a union; strings and names like `feature-x` count nothing. A fileset in a revset (`files(…)`) is reparsed by jj from the same text, so the same count covers it; Before jj compiles anything, `check_syntax` then walks jj's syntax tree of the text and refuses what globset and regex would expand without a bound: a glob (jj's default for a quoted string) whose `{…}` nest deeper than 50 levels, as globset stores, clones and drops them recursively, a regex that nests deeper than 50 levels or compiles to more than 2 MiB, and more than 8 regexes. It also refuses `at_operation()`, which would list what a push or an edit removed since. Symbol resolution parses nothing. The web UI names commits by `commit_id(<full hex>)`, never a bare ID, since jj resolves a bookmark or tag of the same name first.
- **Commit diff** = `jj diff -r X`: from `merges::parent_tree` to the commit's tree, through `MergedTree::diff_stream` and `conflicts::materialized_diff_stream`. Hunks come from jj's line diff (`diffs::hunks`: `unified_diff_hunks` without its comparison of words, which a patch doesn't show and which has no bound), rendered as a unified patch per file for `DiffView`.
- **Conflicted files**: a `MergedTreeValue` with more than one term after jj's trivial resolution (`MergedTree::conflicts`). The file conflict kind (`content`, `modify-delete`, `add-add`, `binary`, `executable`, `type`) is read from its simplified terms, by the first rule that holds: different kinds of entries → `type`; an absent side → `modify-delete`; symlinks or submodules with different targets → `type`; file contents that resolve trivially (only the executable bits differ) → `executable`; a file that is binary (the shared rule below, judged on its first 8000 bytes, which are all that is decoded) → `binary`; no base present → `add-add`; else `content` (an absent base reads as empty, as in jj). jj itself only describes conflicts (`jj resolve --list`: sides, deletions, executables, symlinks, directories), so these rules are Shelter's, documented in `conflicts.rs`. Content regions (`content`, `add-add`) come from `files::merge_hunks` over the file terms simplified by file ID: a resolved hunk becomes a `resolved` region and a conflicted hunk a `conflict` region with its sides and bases. The other kinds get one `conflict` region whose terms each hold one line describing the entry, as `ConflictView` shows them. Labels come from the commit's `ConflictLabels`, simplified with the terms, with jj's `side #n`/`base`/`base #n` fallbacks and its ` (no terminating newline)` note; change ID, commit ID and description are parsed out of labels on the server, like `ConflictView`'s `COMMIT_LABEL`. In a diff, a file whose new side is conflicted and that has a patch also carries its conflict, which `DiffView` shows instead of the patch, while its regions are complete and fit the diff's budget of conflict lines. In the Files view a conflicted file reads as `jj file show` prints it: its text with conflict markers, or for a conflict of different kinds of entries (a file and a symlink, say; `kind_conflict`) jj's description of its terms, the same text a diff shows for it.
- **Conflicted refs**: bookmarks and tags with more than one term are reported in `refs()`. The Overview lists conflicted bookmarks, each linking to the log of `bookmarks(exact:<name>)`.

### Limits

Fields of `Limits` with defaults in `Limits::default()`, not new server options: `max_file_text` (1 MiB of a file in the Files view or the README), `max_dir_entries` (10 000), `max_conflicted_paths` (1000), `max_diff_files` (500), `max_patch_bytes` (512 KiB per file), `max_diff_side_bytes` (8 MiB: a file side, or a conflict's file terms together, that a diff or a conflict reads), `max_conflict_lines` (20 000 lines of regions per conflict, and per diff together), `revset_page_rows`, and `revset_timeout` (10 s, also the deadline of path reads, diffs and conflict reads). The search of a wiki has `wiki_search_bytes`, `wiki_search_time`, and `wiki_text_cache_bytes` ([embedded-subprojects.md](embedded-subprojects.md#search)). Revset text has fixed caps (above). Every truncation is a field of the result: a file's `truncated` and `too_large`, a listing's `entries_truncated`, conflicted paths' `truncated`, a conflict's `truncated`, a diff file's `patch_too_large` and `too_large`, and a diff's `truncated` (it stopped at three quarters of the timeout instead of failing with 503; `changed` counts the paths up to there).

Sizes come from the frame header of the stored object (`shelter_proto::pack::parse_frame_header`, `Project::payload_size`): nothing is decompressed to learn them. A file over the cap is decoded only up to the cap (`Project::read_payload_head`: a ranged read of a raw frame, or a streaming zstd decode of the first bytes, `pack::ZstdHead`); a conflict or diff side over `max_diff_side_bytes` is not decoded at all. The raw endpoint hands the payload's `Bytes` to the response without a copy. Patches stop growing once they pass `max_patch_bytes` (the line counts go on), and per-file work checks the job's cancellation between hunks.

One rule decides binary content for files, diffs, conflicts and flakes (`files::text`): a file is binary when its first 8000 bytes hold a NUL or it is not UTF-8 (a character cut off at the end of a file's first bytes does not count).

## Flake data (F1, implemented)

`src/server/flake.rs` parses; `reads::flake` reads `flake.nix` and `flake.lock` from the root directory of the commit `rev` names (default `trunk()`) with `Snapshot::read_path`, at most 2 MiB each (`MAX_FLAKE_FILE`), and parses both as a job of the project (`repo::job::run`, within `Limits::revset_timeout`), never on an async worker. Nothing is evaluated and no `nix` process runs. Parsing takes time near-linear in the files and recurses on none of their structure.

- `flake.lock` (JSON, `serde_json`), versions 5 to 7 as Nix reads them (`lockfile.cc`); another version is a problem, not a parse. Version 5 may keep `lastModified` and `narHash` in an `info` object, which is merged into `locked`; version 7 adds `parent` (relative path inputs). The result is the nodes reachable from `root` (root first, then breadth first; Nix ignores the others too), each with its inputs (a node, or a `follows` path of names from the root, resolved to its target node as `LockFile::findInput` does, cycles and dangling paths reported), `flake = false`, and its `original` and `locked` references: `type` (as `kind`), `owner`, `repo`, `url`, `rev`, `ref` (as `refName`), `narHash`, `lastModified` typed, every other attribute (`id`, `path`, `dir`, `revCount`, …) kept as a name and a string. Each `follows` path is walked once, with an explicit stack, remembering where it leads, so chains resolve in linear time. `findInput` also fails when one call walks a path twice without a cycle (two follows paths of one walk leading through the same path); only paths that can (they meet a cycle, or a path two walks meet) are walked again as Nix does, within 2^18 steps per file, past which the rest are resolved without that check and a problem says so. A reported cycle names at most 16 paths.
- `flake.nix` through `rnix` 0.15 (a rowan syntax tree, no evaluation). `rnix`'s parser and `rowan`'s tree recurse, and `rnix` bounds only part of it, so before parsing, `flake::scan` reads the tokens as `rnix`'s parser does, with an explicit stack, and stops at the first token `rnix` would read as a syntax error or that nests deeper than `MAX_NIX_DEPTH` (128 levels, counting each bracket, string, attribute path, binding value, and each operand, operator, keyword, and function head of an expression; under 400 KiB of stack in a debug build, real flakes use under 40). Only the text before that token reaches `rnix`, which then parses it without error recovery, and the problem says where it stopped (`has a syntax error at line …` or `nests deeper than 128 levels at line …`). The scan is stricter than `rnix` in one place: a function is read only where an expression starts, as in Nix. A file whose runs of path characters would make `rnix`'s tokenizer quadratic (`a.a.a…`) is not read, with a problem. The top-level attribute set's bindings are flattened, so nested (`inputs = { a.url = …; }`) and flat (`inputs.a.url = …;`) forms read alike: literal `description`; per input `url`, `follows`, `flake`, `inputs.<x>.follows`, its other attributes (`type`, `owner`, `repo`, …) with dotted names, and its whole value when it is not an attribute set (`inputs.x = { };` is an input without attributes); `nixConfig`'s attributes; the `outputs` function's pattern names, `...`, and `@` binding; every other attribute with its dotted name. A value is a literal string, boolean, integer, or list of strings, or else `dynamic` with its source text (interpolation, `let`, `with`, calls, references, `inherit`, and literals of other kinds alike), never guessed. A file that is not an attribute set (e.g. wrapped in `let`) reports what it is instead. Syntax errors, attributes defined twice, and computed attribute names are problems beside the result. The names and values listed are at most four times the file plus 64 KiB; past that a problem says the rest are left out.
- A conflicted, binary, oversized, symlinked, or directory `flake.nix` or `flake.lock` is a problem naming the file, not a parse. Neither file present: no flake (`None`; REST `no_flake`, 404). A `flake.lock` without `flake.nix` is read, with a problem.
- Deviations from the first plan: the parser lives in `src/server/flake.rs`, not `src/server/repo/`, and is pure (no `Snapshot::flake`), since it needs nothing of jj but `read_path`. Its result types are the wire types themselves (`#[treat::schema]` in `flake.rs`, `$/flake` in TypeScript), with `FlakeView` in `reads.rs` around them. A conflicted file is reported as a problem rather than as its conflict; the Files section shows the conflict.

## Compare changes (implemented)

`src/server/compare.rs` (`$/compare`) serves the Compare page's change list: `compare_changes(path, from, to)` resolves both ends to one commit each and evaluates `commit_id(F)..commit_id(T)` on those pinned IDs, at most `MAX_COMPARE_CHANGES` (500) changes in jj's order (`more` beyond). Each listed commit goes to the merged proposal group of this project that landed it (state `merged`, `merged_head_commit_id` listed): from each group head (oldest group first) down its listed parents, stopping at `merged_base_commit_id` and at commits an older group took; no revset per group. Sections come in the order of their first change; one per group, and one per run of adjacent changes no group landed. Line counts (each change's own diff and the from→to tree diff's paths and lines) come from `Snapshot::diff_stats`: one job, three quarters of `revset_timeout`, the side size cap still applies (a `too_large` file counts no lines); a change it does not reach has `null` counts, a tree diff it cuts short is `statsTruncated`. `fromSigner`/`toSigner` name who made each end's signature, when the project accepts it: a user, or `Shelter for {user}`. `proposalsMerged` counts the sections' distinct proposals, `issuesClosed` their linked issues (`proposal_issues`) that are closed now, `contributors` the listed changes' author names (else emails), sorted case-insensitively. The tree diff itself is `compare_revisions`.

## File logs, log counts, and symbols (Code page, implemented)

The Code page ([code-page.md](code-page.md)) reads three things the earlier sections did not.

- **`file_log(path, revset, file, offset, limit)`** (`reads::path_log`, `Snapshot::log`): a `LogPage` of the commits of `revset` (default `all()`, limit 50, both as `project_log`) that change the path `file` or a path below it, as `jj log -r REVSET FILE` lists them; `""` narrows nothing but the root commit, which changes no path. The filter is built from the `RepoPathBuf` that `reads::repo_path` makes of `file` (`merges::changes(FilesetExpression::prefix_path(..))`, intersected with the resolved revset), never parsed from text. A path with `.` or `..` is `bad_path`; a path no commit touched is an empty page; the revset's errors are `project_log`'s.
- **`files(...)` in revset text stays unsupported** (`bad_revset`). jj-lib 0.44 parses a fileset argument only through `RevsetParseContext::fileset_parse_context`, which needs a workspace's `RepoPathUiConverter`. That enum has one variant, `Fs { cwd, base }`, which maps user paths relative to a working directory; the server has none, and making one up would make `files(...)` mean something other than it does in the CLI. jj-lib has a `TODO` for a variant that takes repository paths as they are; when it lands, `snapshot::parse` can pass a workspace context and `files(...)` can work in revset text too.
- **`LogPage::count`** (both logs): the number of commits of the revset (narrowed, for a file log), skipped and paged ones included. `Snapshot::log` counts in the traversal that reads the page: after the page it keeps streaming the revset's commit IDs (no commit is read) until the stream ends, `MAX_LOG_COUNT` (10 000) is passed, or a quarter of `revset_timeout` has gone. Only a finished count is reported; otherwise `count` is `null`, never an estimate. A narrowed log tests each commit's tree for the path, so its count reaches the cap or the time limit sooner than a plain one.
- **`file_symbols(path, rev, file)`** (`reads::file_symbols_at`, `src/server/symbols.rs`): `FileSymbols` with the declarations of a file of the one commit `rev` names, in file order, each `{ name, kind, line }` with `kind` one of `module`, `struct`, `class`, `enum`, `trait`, `interface`, `type`, `impl`, `fn`, `const` and `line` 1-based, counted by `\n` as the code view numbers lines. Each file is parsed into a syntax tree by the tree-sitter grammar of its extension, or by `pulldown-cmark` for Markdown. **The parsers never run in the server**: some files fail an assertion of a grammar's C code, take gigabytes, or stall it, so `parse_worker::Worker` runs them in a child process that it can kill (`src/server/parse_worker.rs` has the limits; [operations.md](../docs/operations.md) lists them). A name is cut after 512 bytes. Limits: at most `MAX_SYMBOLS_FILE` (512 KiB) of the file is read, and a larger file has none; at most `MAX_SYMBOLS` (1000) symbols, `truncated` past them; 2 seconds and 256 MiB for the parser. A parse that takes too long fails with `timeout`, and nothing keeps that answer. A file without an outline is not an error: `unavailable` says why (`language`, `binary`, `too_large`, `conflict`, `not_file`, and `unparsable` for one that ends the parser). A directory is `is_directory`, an absent path `path_not_found`.
- REST has none of the three yet (`log` returns `count`).
- `ProjectRefs` (`project_refs`, REST `refs`) also carries `default_bookmark`, the bookmark `trunk()` names, so the Code page's line field writes `::trunk()` for it.

## Issues navigation

The Open/Closed selector uses `SectionNav` to slide its indicator as soon as a link is picked, while Treat loads the server-rendered issue list. The links preserve search, label, author, and sort, reset pagination, and keep browser history intact. `aria-current` tracks the committed list, not the pending selection.

Author and Sort use the shared `Select` component; Labels is a chips `Combobox` (`multiple`) whose labels an issue must all carry (`IssueQuery.labels`, repeated `?label=` parameters, at most 20). The Labels card in the sidebar toggles a label in or out of that set and highlights the selected ones. All filters apply immediately through Treat navigation, preserve the other filters, and reset pagination; without JavaScript, the same options submit through a GET form (a multi-select for labels).
Below `sm`, Issues and Proposals stretch the state selector across the filter toolbar, then use two equal filter columns with Sort spanning the bottom row. Long selected labels truncate without shifting the layout. At `sm` and above, each dropdown trigger glides to the selected label's width without remounting on query changes. The popup fits its longest option within the available width, so option text stays on one line.

Only the new-issue routes import `create-issue-dialog.tsx`; they pass the list a server-side render callback. Vite groups client references by their importing server chunk, so importing the dialog from the shared list renderer would pull its Markdown editor into list navigation even with Flight prefetched.

## HTTP surface

- **Treat RPCs** (`src/server/reads.rs`), for the web UI, through `SignedIn` like the existing RPCs: `project_refs`, `resolve_revision`, `project_log`, `file_log`, `commit_detail`, `browse_files`, `file_symbols`, `project_readme`, `revision_diff`, `compare_revisions`, `commit_conflicts`, `conflict_file`, and `flake_info` (implemented), and `compare_changes` in `src/server/compare.rs` (above). Commit IDs travel as hex, change IDs as jj's reverse hex, each with its shortest unique prefix length. The DTOs use `#[treat::schema]` and follow `DiffFileData`, onto which the pages map a changed file, while `ConflictView` takes a `ConflictFileView` as it is (a `ConflictRegion` is a record with a `kind` and both `lines` and `sides`/`bases`, since Treat tags data enums as `type`/`value`; `src/lib/conflicts.ts` maps it). A log pages by `offset` within the current operation; every response carries its `op_seq`, so a client sees when the project changed between pages. An RPC error keeps the API error's status and its code, in Treat's kebab-case (`bad_revset` → `bad-revset`). Diff patches quote paths as Git does (`core.quotePath`: C escapes in double quotes for a quote, a backslash, a control character or a byte outside ASCII), so no path can start another file of the patch.
- **REST** under `/api/v1`, as native method files in `src/routes/api/v1/`, JSON, for agents, scripts, and other integrations:
  - `/api/v1/projects/{owner}/{name}/{resource}`: the first two path segments are the project path and the rest the resource, like the protocol's routes (`src/server/rest.rs`); segments are decoded one by one, so a revision with a `/` is one segment when the `/` is encoded as `%2F`. Resources mirror the RPCs (`refs`, `revisions/{rev…}`, `log?revset=&offset=&limit=`, `commits/{id}`, `files/{rev}[/{path…}]` (a directory's entries or a file), `diff/{rev…}`, `compare/{from}/{to}`, `compare/{from}/{to}/changes` (`CompareChanges`), `conflicts/{rev}` (the conflicted paths), `conflicts/{rev}/{path…}` (one conflicted file as regions; `path_not_conflicted` otherwise), and `flake/{rev}` (`no_flake` when the commit has neither file), all implemented). The DTOs are the RPCs', serialized with their wire names.
  - `raw/{rev}/{file…}` returns the bytes, with `Content-Type` sniffed safely (never HTML), `X-Content-Type-Options: nosniff`, and a sandbox CSP. It is `Cache-Control: private, max-age=31536000, immutable` only when `rev` is the full hex ID of the commit it resolved to (a bookmark named like another commit's ID resolves elsewhere and is not), or `commit_id(<full hex>)`, which the web UI links; else `private, no-cache`. For a visitor without an account the immutable one is `public` with `s-maxage=60`. A file of more than 1 MiB is streamed from its pack (`Project::stream_payload`), so a slow client doesn't keep it in memory. A conflict too large to materialize is `conflict_too_large` (409). The web UI uses it for images and downloads.
  - Errors use one JSON body (`{ "code", "message" }`). The protocol's protobuf `Error` and its `protobuf_errors` layer cover only `/api/shelter/`.
  - Proposals (`proposals`, `proposals/{n}`, and the proposal writes) share the routing and the error body; [proposals.md](proposals.md) (P4) lists them.
  - Access: the RPCs and REST (`ApiCaller`, a cookie session or a bearer token) both check that the caller may read the project, with `access::project_path`; an unreadable project answers `404 project_not_found`, like a missing one ([project-visibility.md](project-visibility.md)).
- No RPC or REST endpoint reads an older operation.
- Development only: `SHELTER_DEV_READ_DELAY_MS=<ms>` in a debug build delays `project_log`, `file_log`, `browse_files`, `project_readme`, and `flake_info` by that much, to see the sections' loading states. Release builds ignore it.

## Protocol prefix move

The protocol is a special-purpose sync interface; the general JSON API belongs at the conventional `/api/v1`. The protocol moves to `/api/shelter/v1`, named like its protobuf package `shelter.v1`:

- `/api/` stays the only reserved prefix (`git_http::is_reserved_prefix`), so no new top-level owner name is taken.
- Protocol version 2 would be `/api/shelter/v2` and REST version 2 `/api/v2`, independently.
- `shelter_proto::http::API_PREFIX` is the one constant the CLI and the URL helpers use. The server's protocol routes move from `src/routes/api/v1/` to `src/routes/api/shelter/v1/`, and `protobuf_errors` narrows from `/api` to `/api/shelter/`.
- Stored CLI credentials keep working: `credentials::select` matches entries by server root, which covers any API prefix.
- There is no overlap period: a server serving the protocol at both prefixes would keep REST off `/api/v1`. The move is one breaking change of the protocol (specification §4.1, §5, §7.1–7.2 and the API prefix row of §9). Clients and servers from before the move do not interoperate with ones after it.

## Milestones

| # | Scope | Depends on |
| --- | --- | --- |
| P | Protocol prefix move to `/api/shelter/v1`, with the specification now in `docs/protocol/` (done) | — |
| M0 | `jj-lib` server dependency; Git encoders in `shelter_proto::git`; `ShelterBackend`; per-project jj repo with operation mirroring and `at_op`; `Snapshot::resolve`, `evaluate`, `commit`, `refs` | — |
| M1 | `/api/v1` REST scaffolding and its error body; RPCs and REST for refs, revisions, log, and commit detail (done) | P, M0 |
| M2 | Files: `Snapshot::read_path`, `browse`/`readme`/`raw`, REST `files/{rev}[/{path…}]` and `raw/{rev}/{path…}`, README on the overview page, the Files section (done) | M1 |
| M3 | Diffs: `Snapshot::commit_diff` (against `merge_commit_trees` of the parents) and `compare`, unified patches from jj's line diff, stats, the Commits section with the log and a commit's diff (done) | M2 |
| M4 | Conflicts: conflicted paths and their kinds, structured regions (also in diffs), `conflicted_commits` for the merge checks, conflicted bookmarks on the overview, conflicted files in `ConflictView` (done) | M3 |
| M5 | Flake F1 (`src/server/flake.rs`, `reads::flake`, RPC `flake_info`, REST `flake/{rev}`) and the Flake page (done) | M2 |
| M6 | Signature verification for `trunk_merge_changes_signed` (`src/server/signing.rs`): SSH signatures (sshsig namespace `git`) verified with `ssh-key` against the `signing_keys` of users without a ban (`KeyRing`, `CommitSignature::{Unsigned, Unverified, Verified}`); users register keys through the `signing_keys` RPCs and REST `/api/v1/user/signing-keys`; proposal gates and commits report verified signers (done) | M2 |
| Later | Rename detection (`get_copy_records`), file history, a blame read API (`jj_lib::annotate` backs only proposal diff threads so far, `src/server/repo/annotate.rs`), flake evaluation (F2) in the sandbox | — |

## Testing

- `shelter_proto::git` encoders: round trips through the decoders, and in `crates/shelter-cli/tests` the IDs of commits and trees written by jj's `GitBackend` against our encodings of the same `backend::Commit`/`Tree`.
- `ShelterBackend`: the same commits and trees read through it and through jj's `GitBackend` must be equal.
- `src/tests/`: snapshots on `TestStore` with pushed fixtures, including conflicted commits, divergent changes, conflicted bookmarks, merge commits, a prune that drops commits, and reads of an older operation (`snapshot_at`).
- `npm run check` for the generated RPC types.

## Risks

- `jj-lib`'s API is unstable. The server and the CLI share the `=0.44.0` pin and upgrade together; the backend and mirroring code are where an upgrade breaks.
- The first read of a large project builds the jj index from every commit. The commits come from memory (`CommitGraph`), except the signatures of signed commits, which are read in batches of nearby reads (`Project::read_payloads`); the index files are written to disk.
- Revsets from REST and RPC callers can be expensive. They run on blocking threads with a timeout and a result cap.
- Each `Project` instance keeps the repo at the jj head operation in memory: mirrors build on it, and every loaded operation is built around its index (`RepoLoader::create_from`), so repos share index segments and the index is read from disk only after a restart or when another process moved the head. Each cached repo still keeps its own change-ID index and prefix index (about 130 bytes per commit for the latter). The jj operation store is never garbage-collected, and each stored view holds every bookmark and tag; rebuilding the cache now and then would bound both.

## Documentation to update when implemented

- `README.md`: the application files (`src/server/repo/`, the REST routes in `src/routes/api/v1/`), the `<data>/jj` cache in Storage, and both API prefixes.
- `crates/shelter-proto/src/lib.rs`: its reason for avoiding `jj-lib` ("so that the server does not need to track jj's library API") no longer holds. The crate stays independent for the protocol's sake.
- `Cargo.toml`: move `jj-lib` out of the "CLI-only" group.
