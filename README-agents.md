# Shelter

A hosting service built for [Jujutsu (jj)](https://jj-vcs.dev), with its own sync protocol. This workspace holds the Shelter server, a Rust + React application on the local Treat rewrite, the `shl` CLI, and the protocol specification. Documentation is in [`docs/`](docs/README.md): the [architecture](docs/architecture.md), the [CLI](docs/cli.md), [storage](docs/storage.md), [running in production](docs/operations.md), and the [protocol specification](docs/protocol/specification.md), whose test vectors are in [`conformance/`](conformance/README.md).

| Path | Package | Binary |
| --- | --- | --- |
| `.` (`src/`) | `shelter-server`: the Treat application that serves the protocol from a directory or an S3 bucket | `shelter-server` |
| `crates/shelter-proto` | `shelter-proto`: wire types, Git object encoding and decoding, pack format, shared planner | — |
| `crates/shelter-cli` | `shelter-cli`: jj-cli 0.44 with the Shelter commands | `shl` |

## Set up a computer

Install Nix with flakes enabled, plus Node.js/npm. Check out both Shelter and `treat-rewrite`; their locations do not need to match this computer.

From Shelter's directory, run:

```sh
npm run setup -- /absolute/path/to/treat-rewrite
npm run dev
```

Open http://127.0.0.1:3000 for the home page; the Shelter protocol is under `/api/shelter/v1` at the same address, and `/api/v1` is reserved for the JSON REST API. Ctrl-C stops development. To choose another port:

```sh
npm run dev -- --address 127.0.0.1:3100
```

`npm run dev` (or `bun dev`) also takes the server options of the table below, except `--listen`, such as `npm run dev -- --data /tmp/shelter-data`. `treat dev` starts the server without arguments, so `scripts/treat.mjs` hands them to it as their environment variables; it passes every other option to `treat dev`.

Do not run `npm install` or `bun install` before setup on a new computer: the manifest references local tarballs that setup creates. Setup needs network access for Nix, Cargo, and non-Treat npm dependencies. The first embedded Bun build needs substantial disk space and can take a long time.

### UI annotations

Agentation’s toolbar appears on desktop in development only. It syncs annotations to
`http://localhost:4747`. To read them in oh-my-pi, add `agentation` as a stdio MCP
server with command `npx` and arguments `-y agentation-mcp@1.3.2 server`, then run
`/mcp reload`. If the toolbar is offline, call `agentation_get_all_pending` to start
the server. Add a note and ask your agent to read pending Agentation annotations.

## Flake

The checkout is a flake. Its dev shell is Treat's shell with the Treat revision of `flake.lock`
(the same commit the setup links), so `nix develop` gives you `rustc`, the pinned Bun, and the
test servers without exporting variables by hand:

```sh
nix develop         # enter the dev shell, then npm run dev, cargo nextest run --workspace, ...
nix build .#ci-guest.vmm .#ci-guest.image   # the sandboxed CI runner (agent-docs/proposals.md)
nix flake update treat                      # update the pinned Treat revision
```

`nix flake update treat` changes the revision only in `flake.lock`; the setup still links the
local checkout, and the exact `=version` pins of `Cargo.toml` stay its source of truth. The
sandboxed CI runtime and guest image come from Playpen, whose revision must be the same in
`flake.nix` and `Cargo.toml`.

## What setup owns

- Enters the selected checkout's pinned `nix develop` environment automatically. The other npm commands use that same environment; no manually exported variables or global `treat` installation are needed.
- Runs Treat's `artifact verify` gate to verify the ABI and bridge against current inputs. The gate reuses a matching published runtime instead of rebuilding Bun, but still runs its connected checks. Setup does not run the Biome/TypeScript verification gate.
- Builds the checkout's CLI and copies it and the verified runtime into `.treat-local`.
- Builds and packs `@treatjs/client`, `@treatjs/fonts`, `@treatjs/react`, `@treatjs/schema`, and `@treatjs/vite` with `bun pm pack`. These are built-package tarballs, not links to TypeScript source. `.treat-local/packages` is the local package store; nothing is uploaded and no registry service runs.
- Names tarballs by version and SHA-256, and records local `file:` dependencies and overrides in `package.json`. All Treat packages, including transitive copies, come from the same checkout. Pins frontend versions to Treat's Vite peer dependencies and TypeScript to `versions.toml`.
- Links `.treat-local/source` to the supplied checkout for Cargo's relative path dependencies. Copies its Rust toolchain pin and generates the application types with `treat gen`.

The root layout declares Inika, Roboto Slab, and Roboto Mono through Treat's font plugin. The theme uses the generated stacks with metric-matched fallbacks, and the layout preloads only regular Latin Inika.

Commit application source, scripts, `package.json`, `bun.lock`, `Cargo.toml`, `Cargo.lock`, and `rust-toolchain.toml`. `.treat-local`, `node_modules`, `.treat`, `dist`, `target`, and `shelter-data` are machine-local/generated and ignored. Open this directory in RustRover after setup.

Stop running Shelter commands before rerunning setup. Run the same setup command after updating Treat or moving its checkout. Setup refreshes the local packages, runtime, CLI, lockfiles, and types without replacing application code or removing added dependencies. If Treat's release version changes, update the two exact Treat versions in `Cargo.toml` as the setup diagnostic directs, then rerun setup. Rust dependencies remain linked to the selected checkout, so avoid changing it underneath a running session.

## Commands

```sh
npm run gen    # regenerate Treat's types
npm run check  # sync and type-check application TypeScript
npm run build  # current Treat release-profile build (not a D release bundle)
npm start      # run target/release/shelter-server with the local runtime

cargo nextest run --workspace   # protocol, server API (temporary store), and CLI tests
scripts/e2e.sh           # the CLI, stock jj, and git against a real release server
```

Before D is complete, `build`/`start` are local-machine workflows, not distributable deployment artifacts. Move this checkout to another computer by rerunning setup on the destination, not by copying binaries.

`npm start` passes its arguments to the server. Without a subcommand it serves. `prune <project-path>` removes content no bookmark, tag, proposal ref or pinned commit reaches, and `unpin --project <project-path> <commit-id>...` releases commits pinned for proposal history so the next prune can remove them ([docs/storage.md](docs/storage.md#prune)); `clear-build-cache <project-path>` drops what a project's trunk CI jobs saved for later ones ([docs/operations.md](docs/operations.md#after-a-bad-trunk-commit)); `adopt-store` ties the stored files to this database after a refused start ([docs/storage.md](docs/storage.md#the-store-id)); none of them needs a Treat runtime, so `cargo run -- prune <project-path>` works too. Upgrade every process on a data directory together ([docs/operations.md](docs/operations.md#upgrades)). Each option also reads its environment variable; a new option also needs its entry in `SERVER_OPTIONS` of `scripts/treat.mjs` for `npm run dev`:

| Option | Variable | Default |
| --- | --- | --- |
| `--data` | `SHELTER_DATA` | `./shelter-data`: the SQLite database `shelter.db`, and the pack files in `assets/` unless an S3 bucket holds them |
| `--s3-bucket`, `--s3-endpoint`, `--s3-region` | `SHELTER_S3_BUCKET`, `SHELTER_S3_ENDPOINT`, `SHELTER_S3_REGION` | unset, unset, `us-east-1`; credentials from `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` |
| `--listen` | `SHELTER_LISTEN` | `127.0.0.1:7070`; `npm run dev` uses its own address |
| `--max-pack-mib`, `--max-inline-pack-mib` | `SHELTER_MAX_PACK_MIB`, `SHELTER_MAX_INLINE_PACK_MIB` | `1024`, `8` |
| `--clone-cache-mib`, `--cache-mib` | `SHELTER_CLONE_CACHE_MIB`, `SHELTER_CACHE_MIB` | `256`, `512` |
| `--project-idle-secs`, `--compact-min-packs` | `SHELTER_PROJECT_IDLE_SECS`, `SHELTER_COMPACT_MIN_PACKS` | `600`, `32` |
| `--shutdown-secs` | `SHELTER_SHUTDOWN_SECS` | `30` ([docs/operations.md](docs/operations.md#stopping-and-restarting)) |
| `--ci-vmm`, `--ci-image` | `SHELTER_CI_VMM`, `SHELTER_CI_IMAGE` | unset: no sandbox CI ([agent-docs/proposals.md](agent-docs/proposals.md#running-sandbox-checks)) |
| `--ci-cpus`, `--ci-memory-mib`, `--ci-check-timeout-secs` | `SHELTER_CI_CPUS`, `SHELTER_CI_MEMORY_MIB`, `SHELTER_CI_CHECK_TIMEOUT_SECS` | `2`, `4096`, `300` |
| `--ci-cgroup` | `SHELTER_CI_CGROUP` | `off`; or `self`, or the absolute path of a delegated cgroup ([docs/operations.md](docs/operations.md#cgroups)) |
| `--ci-build-cache-mib`, `--ci-public-cache-mib` | `SHELTER_CI_BUILD_CACHE_MIB`, `SHELTER_CI_PUBLIC_CACHE_MIB` | `20480`, `20480`; `0` turns a cache off |
| `--ci-debug-sessions`, `--ci-debug-sessions-per-user`, `--ci-debug-idle-secs`, `--ci-debug-session-secs` | `SHELTER_CI_DEBUG_SESSIONS`, `SHELTER_CI_DEBUG_SESSIONS_PER_USER`, `SHELTER_CI_DEBUG_IDLE_SECS`, `SHELTER_CI_DEBUG_SESSION_SECS` | `4`, `2`, `900`, `7200` ([docs/operations.md](docs/operations.md#debugging-failed-builds)) |
| `--ci-debug-snapshot-mib`, `--ci-debug-snapshot-secs` | `SHELTER_CI_DEBUG_SNAPSHOT_MIB`, `SHELTER_CI_DEBUG_SNAPSHOT_SECS` | `16384`, `7200`; `0` MiB keeps no failed builds |

## Storage

Pack files and cached full clones are Treat Assets: content-addressed by SHA-256 (a pack's ID is its Asset ID), one asset namespace per project, in a directory or an S3 bucket. The SQLite database holds their rows and Shelter's records: projects, the operation log, and which packs and clone snapshots each project may read. Publishing an operation inserts `(project_id, seq)` once, so pushes stay linearizable, and marks the packs it lists in the same transaction.

Nothing needs a `gc` command any more. Each minute the server releases uploads that no operation published within 24 hours, and packs and clone snapshots that the latest operation stopped listing (compaction, `prune`) more than 10 minutes ago. The asset collection, which runs each minute, then deletes the bytes of each Asset without a reference whose last upload is more than an hour old.

The SeaORM `projects` table mirrors the records for the home page, which reads it through the `allProjects` RPC. The server maintains the mirror when projects change and catches it up on startup.

Issue and proposal search use separate project-scoped Treat FTS5 indexes over titles and descriptions. Free text matches word prefixes and double quotes match phrases. Structured filters apply before pagination, including proposal merge readiness. Startup backfills existing rows; SQLite triggers queue changes in the same transaction as the write, and text searches apply pending changes before querying the relevant index.

Inside a project, ⌘K (Ctrl+K on other platforms) keeps local navigation commands and adds up to five indexed issues and five proposals. Enter `#123` to jump directly to a project work item by number. The site-wide palette remains navigation-only.

SQLite allows one serving process per data directory. Several server processes sharing one store need Treat's Postgres stores, which Shelter does not use yet.

Each project also has a jj repository in `<data>/jj/<project id>/`, a cache of derived data for project reads: jj's operation log mirroring the server's operations (each one when a read first needs it), and jj's commit index. Commits, trees, and files stay in the packs. The cache stays on the local disk with S3 storage too; deleting it loses nothing, since the next read rebuilds it. When an operation dropped commits the cache still lists (`prune`), the next read clears and rebuilds it; compaction drops no commits and leaves it alone. After restoring the database or the packs from an older backup, delete `<data>/jj`: the cache maps operation numbers to the views it mirrored, and a restored store reuses those numbers.

## Using the CLI

A server hosts **projects**, addressed by path (`owner/name`). On your computer, each one is an ordinary jj repository with a Shelter remote. `shl` is a complete jj 0.44 plus the Shelter commands, so a separate `jj` binary on the same repositories must be 0.44 as well.

```sh
cargo build -p shelter-cli && export PATH="$PWD/target/debug:$PATH"
shl server add local http://127.0.0.1:3000   # the first server becomes the default

shl init demo && cd demo
echo hello > README.md
shl describe -m "Initial commit" && shl bookmark create main -r @
shl project create alice/demo                # creates it and adds the remote origin
shl push -b main
cd .. && shl clone alice/demo demo2
```

Wherever a command takes a project, it accepts a full URL (`http://127.0.0.1:3000/alice/demo`), `ALIAS:PATH` (`local:alice/demo`), or a bare path on the default server (`alice/demo`).

| Command | Does |
| --- | --- |
| `shl init [DEST]`, `shl clone PROJECT [DEST]` | Create a jj repository, empty or from a project |
| `shl fetch`, `shl push` | Sync with a Shelter remote, like `jj git fetch`/`push` |
| `shl project create PROJECT [--remote NAME]` | Create a project; inside a workspace also add it as remote `NAME` (default `origin`) |
| `shl project info [TARGET]`, `shl project log [TARGET]` | Show a project, or its server operation log; `TARGET` is a remote name or a project (default: the default remote) |
| `shl project list [SCOPE]` | List projects on a server, optionally of one owner (`acme`, `local:acme`) |
| `shl project edit [TARGET] [--description D] [--default-bookmark B] [--path NEW]` | Change a project's description or default bookmark, or move it to another path on the same server; remotes in the workspace follow the move |
| `shl project collaborators list\|invite\|role\|remove\|leave` | Manage who works on a project, or leave it |
| `shl project invites list\|accept\|decline` | Answer invites to projects |
| `shl project delete [TARGET] [--yes \| --cancel]` | Delete a project and its history from the server in 7 days, or cancel that; asks you to type its path unless `--yes` |
| `shl remote add\|remove\|set-url\|list` | Manage the workspace's Shelter remotes |
| `shl server add\|remove\|list\|default` | Manage global server aliases (`$SHELTER_SERVERS`, default `<config dir>/shelter/servers.toml`) |
| `shl auth login\|logout [SERVER]`, `shl auth list` | Store credentials for a server alias or URL (`$SHELTER_CREDENTIALS`, `<config dir>/shelter/credentials.toml`) |

To reach the Shelter commands from a stock `jj` as `jj shl …` (or `jj shelter …`), add these aliases to your jj user config (`jj config edit --user`). They run `shl` from `PATH` in the workspace `jj` resolved, so `jj -R <path> shl …` works too:

```toml
[aliases]
shl = ["util", "exec", "--", "sh", "-c", 'if [ -n "$JJ_WORKSPACE_ROOT" ]; then exec shl -R "$JJ_WORKSPACE_ROOT" "$@"; else exec shl "$@"; fi', "jj shl"]
shelter = ["shl"]
```

## Plain Git access

Every project is also a read-only Git repository over Smart HTTP (protocol v1 and v2), for CI checkouts, package managers, mirrors and anyone without `shl`. Bookmarks are its branches, tags its tags, and the default bookmark its `HEAD`; conflicted bookmarks and tags have no single target and are left out.

```sh
git clone http://127.0.0.1:3000/alice/demo.git   # or …/alice/demo
git clone --depth 1 http://127.0.0.1:3000/alice/demo.git
```

Shallow clones and fetches (`--depth`, `--unshallow`) work; `--shallow-since`, `--shallow-exclude`, `--deepen` and partial clones (`--filter`) are refused. `git push` is refused: push with `shl push`. Packs carry deltas against the previous version of each file, and full clones are cached per view like `shl clone`'s, within `--clone-cache-mib`.

## Application files

- `src/main.rs`: application state, command line, trusted local runtime loading, and HTTP serving with the API layer.
- `src/routes/api/shelter/v1`: native method files of the protocol endpoints. `projects/[...rest]` takes every `/api/shelter/v1/projects/{owner}/{name}[/{endpoint}]` request: `GET`/`POST` for the project and its endpoints, `PATCH` to update or move a project, `DELETE` to schedule its deletion, or to cancel that at `/deletion`.
- `src/routes/api/v1`: native method files of the JSON REST API, outside the protocol. `projects/[...rest]` takes `GET /api/v1/projects/{owner}/{name}/{resource}` for a browser session or a bearer token; `src/server/rest.rs` serves the resources (refs, revisions, log, commits, files, raw bytes, diffs, comparisons, conflicts, flake) and its JSON error bodies.
- `src/routes/healthz/get.rs`: liveness probe.
- `src/routes/page.tsx`, `layout.tsx`, `layout.css`, `not-found.tsx`: the home page, which shows the server facts through `$/overview` and the projects through `$/projects`, the document, and the 404 page. The root layout wraps every page except a project page in the site shell; `not-found.tsx` brings the site shell itself for a path that names no project.
- `src/routes/new/page.tsx`: the New repository page. `src/components/new-project-form.tsx` posts to `create_project` in `src/server/new_project.rs`, which creates `{viewer}/{name}` with the Git (SHA-1) object format, makes the viewer its owner, and, with the trunk option, writes a first commit on the root commit (optionally with a `flake.nix` that has `checks` and a `README.md`) and publishes the default bookmark at it.
  The owner picker uses the shared Select and lists the signed-in account; the adjacent name field previews the repository address as you type.
- `src/routes/[owner]/[project]`: the project pages, one route directory per page: `page.tsx` is the overview (`/{owner}/{project}`), and `issues/`, `code/`, `changes/`, `proposals/`, `flake/`, `releases/` and `settings/` hold their sections' pages (`issues/[number]`, `code/[rev]/[...file]`, `proposals/[number]/changes`, …), each a thin page over its component; `files/` and `commits/` only redirect to `code/` and `changes/`. `src/lib/project-route.ts` builds their URLs from the route strings (`projectHref(path, "/issues/[number]", { number })`), so a link to a page that doesn't exist fails the typecheck. The layout reads the header through `$/projects` (`projectHeader`) and wraps the pages in the project shell, so the shell stays mounted while the section changes. A path below a project that names none of its pages lands on `[...rest]/page.tsx`, which gives `not-found.tsx` inside the project shell. Keep `loading.tsx` out of `src/routes`: a loading boundary there remounts this layout on each section change.
- `src/components/shell`: the app shell: the site and project headers at phone, `md` and `xl` widths, the section nav with its sliding pill, the Clone, •••, and account menus, the ☰ sheets of phones, and the ⌘K command palette. The account controls show the signed-in viewer of `$/viewer`.
- `src/components/project-overview.tsx`, `project-code.tsx`, `project-files.tsx`, `project-commits.tsx`, `file-view.tsx`, `markdown.tsx`: the Overview section (a notice of conflicted bookmarks; a bar with the latest published release and the default bookmark's change; the README of the default bookmark, rendered from Markdown without raw HTML; and summaries of the root directory and the flake's inputs), the Code section (`/{owner}/{project}/code[/{rev}[/{file…}]][?revset=&offset=]`: the change the page reads with a link to its diff, directory listings, highlighted files, images, conflicted files in `ConflictView` when their lines conflict, links to the raw bytes, the Changes rail that lists a revset's changes and picks the revision, and a file's `Symbols | History` sidebar; see `agent-docs/code-page.md`), a change's page (`/{owner}/{project}/changes/{rev}`: one commit and its diff against its parents in `DiffView`, conflicted files as `ConflictView`), the safe Markdown renderer, and the mapping of the server's conflicts onto `ConflictView`'s types.
- `src/components/project-releases.tsx`, `release-form.tsx`: the Releases section (`/{owner}/{project}/releases[?q=]`: the latest release with its notes and downloads, older releases folded, a maintainer's drafts; `/releases/{tag}`: one release; `/releases/new[?draft=]`: the release form). See `agent-docs/releases.md`.
- `src/components/project-flake.tsx`: the Flake section (`/{owner}/{project}/flake[/{rev}]`): the description, the inputs of `flake.nix` joined with their locked revisions and `follows` from `flake.lock`, `nixConfig`, the `outputs` arguments, computed values as `dynamic` with their source, and the problems that kept a file from being read.
- `src/components/project-list.tsx`: the project list of the home page, from the `allProjects` read of the page render.
- `src/server/api.rs`: the protocol's HTTP layer, which the native method files call, and `protobuf_errors`, the layer that gives each `/api/shelter` error its protobuf body and serves protobuf bodies as pretty-printed JSON in `text/plain` to requests that accept `text/html`, so API routes open in a browser.
- `src/server/releases.rs`, `src/server/repo/archive.rs`: releases (drafts, publishing a tag with its source archive, downloads) and their RPCs and REST handlers; the deterministic `.tar.gz` of a commit's tree.
- `src/server/reads.rs`, `src/server/symbols.rs`: project reads for the web UI and the REST API (refs, revisions, logs and their counts, a path's log, commits, directory listings and files, a file's symbols from a per-language line matcher, the README, raw bytes, commit diffs and comparisons, conflicted paths and conflicted files as regions, flakes), their `#[treat::schema]` types, and the RPCs `projectRefs`, `resolveRevision`, `projectLog`, `fileLog`, `commitDetail`, `browseFiles`, `fileSymbols`, `projectReadme`, `revisionDiff`, `compareRevisions`, `commitConflicts`, `conflictFile` and `flakeInfo`.
- `src/server/flake.rs`: the static read of a flake (no evaluation): `flake.lock`'s input graph from the root with `follows` resolved (lock versions 5 to 7), and the literal parts of `flake.nix` parsed with `rnix` (description, inputs in nested and flat forms, `nixConfig`, the `outputs` arguments), with computed values reported as `dynamic`.
- `src/server/overview.rs`: the server facts of the home page.
- `src/server/projects.rs`: the SeaORM project mirror, the home page's `allProjects` RPC, and `project_header`, which returns the project, its open issue and proposal counts, and whether the viewer maintains it.
- `src/server/viewer.rs`: `shell_viewer`, the signed-in user of the app shell and the counts of their open proposals and assigned issues.
- `src/server/storage.rs`: the SQLite records and the Treat Assets of each project, and the release of expired packs.
- `src/server/{project,ingest,pack_file,push,fetch,graph,cache}.rs`: the per-project index and commit graph, pack uploads, push, and fetch.
- `src/server/git_http.rs`, `git_pack.rs`: read-only Git Smart HTTP, and the Git packs it sends.
- `src/server/prune.rs`: the `prune` and `unpin` commands.
- `src/server/repo/`: project reads with jj's semantics (no `mod.rs`: `treat::modules!()` makes each directory under `src/server` a module of its files), bounded by the read fields of `Limits` (see `agent-docs/project-reads.md`). `backend.rs` is `ShelterBackend`, jj's commit backend over a project, with file sizes from frame headers and reads of a file's first bytes that decode no more; `job.rs` runs jj work on blocking threads within process and project limits, with deadlines, cancellation, and a scratch session for the objects jj writes; `jj_repo.rs` the per-project jj repository in `<data>/jj` and the mirroring of operations; `snapshot.rs` `Registry::snapshot` and `Snapshot`, which resolves revisions and evaluates revsets at one operation, refusing revsets too long or too deeply nested for jj's recursive parser; `files.rs` reads a path of a commit, a merged directory listing or a file (a conflicted one as `jj file show` prints it), and holds the one rule for binary content; `diffs.rs` a commit's diff against its parents and comparisons, as unified patches with Git-quoted paths; `conflicts.rs` a commit's conflicted paths and their kinds, a conflicted file as resolved and conflicted regions, and the conflicted commits of a revset (for merge checks).
- `src/tests`: API, conformance, prune and release, and project read tests on a temporary store.
