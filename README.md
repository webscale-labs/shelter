# Shelter

Shelter is a self-hosted code forge (similar in spirit to GitHub or GitLab) built around [Jujutsu (`jj`)](https://jj-vcs.dev) instead of Git.

A live instance is running at https://shelter.webscale.now/.

Unlike Git forges that only accept `jj` through Git compatibility, Shelter speaks its own Jujutsu-native sync protocol. It tracks change IDs across rewrites, stores conflicted commits and bookmarks as ordinary data, and applies fetches with `jj` semantics. For CI, package managers, and plain `git` users, every project is still available over read-only Git Smart HTTP.

## Key terms and why we chose this stack

Shelter builds on a few newer tools outside the usual Git and Node.js stack. Here is a quick guide to the terms that come up throughout this repo and why we went with them.

- **Jujutsu (`jj`):** A newer version control system that works alongside or instead of Git. Whereas Git centers on immutable commits, Jujutsu centers on *changes*: when you edit a change, `jj` creates a new underlying commit while keeping the same **change ID** and automatically rebasing any child changes on top. Branches are just **bookmarks** pointing at changes, merge conflicts can be recorded directly inside commits rather than blocking your work, and **revsets** are a small query language for selecting sets of changes (for example, everything between two revisions).
- **Why Jujutsu instead of Git?** Hosting the Git protocol directly is expensive on the server and notoriously hard to protect from AI scrapers hammering dynamic repository URLs. Designing around Jujutsu and our own sync protocol (`shelter.v1`) makes hosting simpler, lets code review follow changes cleanly across rewrites and conflicts, and gives us a better foundation for future developer tooling. We still expose read-only Git access so standard `git` clients can clone any project.
- **Proposals and merge groups:** Proposals are Shelter's equivalent of pull requests. Because Jujutsu makes it natural to stack several small changes on top of one another, a single proposal can be split with **cut points** into **merge groups**. Maintainers can merge the bottom group while the server automatically rebases the remaining changes onto trunk.
- **Nix, flakes, and binary caches:** Nix is a reproducible package manager and build system. Instead of writing ad-hoc CI scripts in YAML, a project declares its dependencies, packages, and checks in `flake.nix` (with exact versions pinned in `flake.lock`). When Shelter runs CI on trunk, it saves the compiled outputs (packaged as `.nar` archives) into a **Nix binary cache** so contributors can download pre-built binaries instead of compiling from scratch.
- **Playpen:** A lightweight VM sandbox that runs Nix evaluation and CI checks inside disposable Linux virtual machines, filling the same role as an isolated GitHub Actions runner.
- **Treat:** Nea's custom full-stack framework for Rust and React. Conceptually it works much like Next.js (file-based routing, server rendering, and server functions called from React), except the backend is written in Rust and automatically generates typed TypeScript bindings for the frontend.

## Responsibility split

In our original proposal ([src/proposal.typ](src/proposal.typ)), we divided the project along backend/VCS vs. forge/CI lines:

- Nea was set to own the version-control and storage backend, the Shelter CLI and remote protocol, repository creation/import/deletion, file/diff/history/op-log browsing, the repository homepage and core navigation, and remaining design-system integration.
- Leah was set to own the full CI subsystem (sandbox lifecycle, evaluation/builds, logs/status, artifacts, cache reads/writes, and CI UI), flake/output visualization, authentication/accounts/profiles, issues, proposals, releases, project settings, secret management, and wiki management/rendering.

As the project came together, some of that shifted in practice, especially around shared backend infrastructure and CI. Pulling from our commit history across Shelter and its companion repos:

- Nea built the `shelter-server` VCS/storage engine, `shelter-proto`, the `shl` CLI, the conformance suite, read-only Git Smart HTTP, and the `jj-lib` project read layer (`Snapshot`, Treat RPCs, and the `/api/v1` REST API). Beyond the initial split, Nea also built the Treat framework (though that is not part of the assignment), and the design system which expands past the scope of the assignment, the app shell and command palette (`⌘K` / `Ctrl+K`) with work-item search, the Code page (file tree, symbols, and history rail) and revset Compare page, the initial Flake page (`flake.nix`/`flake.lock` static parser and UI), the proposals backend and `shl pr` CLI (anonymous proposal refs, merge groups, auto-rebase, reviews, and inline threads), the initial releases backend and UI (drafts, publishing, and deterministic `.tar.gz` archives),  API tokens, trunk protection, SSH commit signature verification, issue editing/deletion and worklists, project creation, and server error-handling cleanup.
- Leah initialized the repository and local Treat setup, migrated all 28 database schemas to SeaORM 2.0 (TypeIDs, enums, and startup schema sync) along with `.env` loading, and built GitHub OAuth2 authentication, server sessions, and the admin invite directory. Leah also built contributor profiles and independent browser/CLI session management, the project settings UI (trunk rules, custom issue types, and Danger Zone scheduled deletion), the issues web UI (lists, detail views, templates, assignees, and upvotes), the project proposals web UI (proposals index, filters, new bookmark proposal form, merge-group cut points, reviews, and inline diff threads), the signed per-project Nix binary cache (`nix_cache.rs`, NAR export/serving, and `shelter_builds`) with pinned release package downloads, and the initial README draft.

## Differences from the MVP

Here is how the finished app compares to the End of Semester MVP and tech stack outlined in [src/proposal.typ](src/proposal.typ).

### Stack and architecture

- SQLite instead of PostgreSQL. Shelter runs on SQLite through SeaORM 2.0, sharing one connection pool with Treat Assets and VCS metadata. Object storage supports both local disk and S3-compatible buckets.
- Playpen instead of CubeSandbox, all in one binary. Sandboxed Nix evaluation and CI checks run in disposable [Playpen](https://github.com/webscale-labs/playpen) VMs (`x86_64-linux`) managed directly by `shelter-server`, rather than split across three separate backend services. Treat was ready in time, so we never needed the Next.js fallback.

### Built beyond the MVP

- Full `shl` CLI instead of basic push/pull. The MVP scoped the CLI down to pushing and pulling with no proposal commands. In practice, `shl` ships as a full `jj` 0.44 binary extended with `shl pr` (create, update, list, checkout, and merge groups), `shl project`, `shl remote`, `shl server`, `shl auth` (device flow), and `shl key`, while staying compatible with stock `jj` 0.44.
- Read-only Git Smart HTTP. Not part of the MVP, but every project can now be cloned and fetched with plain `git` (protocol v1 and v2, including shallow `--depth` clones).
- Advanced code review, stacked proposals, and web proposal creation. The MVP left out advanced code review and creating proposals from the web. Shelter includes inline diff comment threads tracked across rewrites, per-file `Viewed` checkboxes, per-change review progress, stacked merge groups with cut points and server-side auto-rebase, anonymous proposal refs (`pr-N`), and a web form for opening bookmark proposals.
- Historical code browsing, symbols, and file history. The MVP limited file browsing to the current state with no history views. The Code page lets you browse any revision or revset via the Changes rail, inspect individual changes, view per-file commit history, and jump to parsed symbols, alongside the revset Compare page.
- Signed per-project Nix binary cache and richer releases. Releases generate deterministic `.tar.gz` source archives, pin exact-commit Nix package NARs from passing trunk builds, and serve a signed per-project Nix binary cache (`nix-cache-info`, `.narinfo`, and NAR endpoints) with copyable `nix copy` and `nix profile install` commands.
- REST API and protocol spec. The MVP scoped out a documented API; Shelter ships a JSON REST API under `/api/v1` plus a normative `shelter.v1` protocol specification with conformance vectors.
- Worklists, command palette, and account administration. Global `/issues` and `/proposals` worklists, `⌘K` / `Ctrl+K` quick search and list filtering, contributor profiles, an admin invite directory, separate browser and CLI session management, and 7-day scheduled project deletion instead of immediate deletion.

### Still out of scope

- Intentional MVP exclusions that remain unbuilt: no web editing of files outside a project’s wiki, no user or email notifications, no multi-tenancy, no homepage inbox or feedback form, no secret management, pipelines, or pushing to external Nix caches. The whole site remains invite-only behind GitHub OAuth sign-in.
- Release signing: release downloads don't yet have a separate release-signing key or `shelter verify` tool.

## Features

- Jujutsu-native hosting and sync over a custom HTTP/protobuf protocol (`shelter.v1`), backed by content-addressed pack storage (local disk or S3), linearizable atomic pushes, and cached full clones.
- The `shl` CLI: a full `jj` 0.44 binary with Shelter commands (`shl clone`, `shl fetch`, `shl push`, `shl pr`, `shl project`, `shl remote`, `shl server`, `shl auth`, `shl key`) that works alongside stock `jj` 0.44 in the same workspace.
- Proposals and merge groups for both named bookmarks and anonymous proposal-owned refs (`pr-N`), with cut points for stacked merges, inline diff comments that survive rewrites, and server-side auto-rebasing after partial merges.
- Code, changes, issues, and releases: browse files, symbols, diffs, and conflict regions; search and filter issues and proposals from the `⌘K` / `Ctrl+K` palette; publish immutable releases with deterministic `.tar.gz` source archives and pinned Nix package downloads.
- Nix flakes, sandboxed CI, and binary cache: inspect `flake.nix` and `flake.lock`, run sandboxed Nix CI checks inside [Playpen](https://github.com/webscale-labs/playpen) VMs on proposals and trunk pushes, and serve a signed per-project Nix binary cache populated by passing trunk builds.
- Hosted static sites: publish the package `site` of a flake from trunk, with previews of proposals, custom domains, and sites that only readers of the project can open. It works behind [any reverse proxy](docs/operations.md#hosted-sites).
- Apps, off by default: a server program of a flake, for trunk and for each proposal, in a microVM that starts with its first visitor and stops when nobody uses it ([docs](docs/operations.md#apps)). An app can store data, which Shelter backs up, tests and restores ([docs](docs/operations.md#stored-data)).
- Access control and signing: invite-only GitHub OAuth2 sign-in, device-flow API tokens for CLI and Git access, SSH commit signature verification, and configurable trunk protection rules.
- Read-only Git Smart HTTP (protocol v1 and v2, including `--depth` shallow clones) so plain `git` clients can clone and fetch any project.

## Workspace layout

| Path | Package | Binary | Role |
| --- | --- | --- | --- |
| `.` (`src/`) | `shelter-server` | `shelter-server` | Rust + React web app (built on Treat), sync protocol, REST API, Git Smart HTTP, sandboxed CI, and Nix binary cache |
| `crates/shelter-proto` | `shelter-proto` | — | Wire protobuf types, Git object encoding/decoding, pack format, and shared object planner |
| `crates/shelter-cli` | `shelter-cli` | `shl` | `jj-cli` 0.44 with Shelter commands |

## Getting started

### Prerequisites

- [Nix](https://nixos.org/) with flakes enabled
- Node.js and `npm`
- Local checkouts of both `shelter` and `treat-rewrite`

### Setup and local development

Skip `npm install` and `bun install` at first and run `npm run setup` instead. Setup builds and packs the local Treat tarballs into `.treat-local/` before installing dependencies.

```sh
npm run setup -- /absolute/path/to/treat-rewrite
npm run dev
```

Once it's up, open `http://127.0.0.1:3000`. The sync protocol lives at `/api/shelter/v1` and the JSON REST API at `/api/v1`.

For local web sign-in, create a GitHub OAuth App with `http://127.0.0.1:3000/sign-in/github/callback` as the callback URL and export:

```sh
export SHELTER_ORIGIN=http://127.0.0.1:3000
export GITHUB_CLIENT_ID=<your-client-id>
export GITHUB_CLIENT_SECRET=<your-client-secret>
export SHELTER_ADMIN_GITHUB_LOGINS=<your-github-username>
```

You can also pass a custom listen address or server flags straight to `npm run dev`:

```sh
npm run dev -- --address 127.0.0.1:3100 --data /tmp/shelter-data
```

### Nix dev shell and sandboxed CI guest

The repo includes a Nix flake with Treat's dev shell and Playpen's CI runtime and guest image:

```sh
nix develop                                 # enter the dev shell (rustc, pinned Bun, tools)
nix build .#ci-guest.vmm .#ci-guest.image   # build the sandboxed CI runner and image
```

Pass the built paths via `--ci-vmm` / `SHELTER_CI_VMM` and `--ci-image` / `SHELTER_CI_IMAGE` to turn on sandboxed CI in the server. It needs Linux 5.12 or later. Build all three from the same checkout, also when you update.

### Common commands

```sh
npm run gen              # regenerate Treat TypeScript bindings
npm run check            # sync bindings and typecheck TypeScript
npm run build            # release-profile build of shelter-server
npm start                # run target/release/shelter-server with the local runtime
cargo nextest run --workspace   # run protocol, server, and CLI tests
npm test                 # run frontend helper tests
scripts/e2e.sh           # end-to-end test with shl, stock jj, and git
```

## Using the CLI

Build `shl` and put it on your `PATH`:

```sh
cargo build -p shelter-cli
export PATH="$PWD/target/debug:$PATH"
```

Add a server, sign in, create a project, and push:

```sh
shl server add local http://127.0.0.1:3000   # first server becomes the default
shl auth login local                         # device flow (or --with-token)

shl init demo && cd demo
echo "# Demo" > README.md
shl describe -m "Initial commit"
shl bookmark create main -r @
shl project create alice/demo                # creates project and adds remote 'origin'
shl push -b main

cd .. && shl clone alice/demo demo2
```

Open or update a proposal from your working copy:

```sh
shl pr -t "Add feature"                      # creates or updates an anonymous proposal
shl pr list
shl pr checkout 1
```

Anywhere a command expects a project reference, you can pass a full URL (`https://shelter.example.com/alice/demo`), `ALIAS:PATH` (`local:alice/demo`), or a bare `owner/name` on your default server.

### Using Shelter from stock `jj`

Since `shl` uses jj's Git backend and matches `jj` 0.44's repository format, you can keep using stock `jj` 0.44 day to day and call Shelter as `jj shl …`. Add these aliases in `jj config edit --user`:

```toml
[aliases]
shl = ["util", "exec", "--", "sh", "-c", 'if [ -n "$JJ_WORKSPACE_ROOT" ]; then exec shl -R "$JJ_WORKSPACE_ROOT" "$@"; else exec shl "$@"; fi', "jj shl"]
shelter = ["shl"]
```

Check [docs/cli.md](docs/cli.md) for the full command reference.

## Read-only Git access

Every project is also served over read-only Git Smart HTTP (v1 and v2). Bookmarks show up as branches, tags as tags, and the default bookmark as `HEAD` (conflicted refs are skipped):

```sh
git clone https://shelter.example.com/alice/demo.git
git clone --depth 1 https://shelter.example.com/alice/demo.git
```

When prompted for credentials, use any username with a Shelter API token as the password. `git push` is disabled; use `shl push` instead.

## Project Nix binary cache

Passing trunk CI builds automatically populate a signed per-project Nix binary cache. Each project signs with its own key. Add a project's cache to your Nix config with the public key that its Flake page shows:

```nix
nix.settings.substituters = [ "https://<host>/api/v1/projects/<owner>/<name>/nix-cache" ];
nix.settings.trusted-public-keys = [ "shelter-cache-<project>:<public-key>" ];
```

For private caches, authenticate with a Shelter API token through Nix's `netrc-file` (`machine <host> password <token>`).

## Server configuration and operations

`shelter-server` reads configuration from CLI flags or matching environment variables:

| Flag | Environment variable | Default | Description |
| --- | --- | --- | --- |
| `--data` | `SHELTER_DATA` | `./shelter-data` | Directory for `shelter.db`, `assets/` (when not using S3), `jj/` read cache, and generated keys |
| `--listen` | `SHELTER_LISTEN` | `127.0.0.1:7070` | Listen address (`npm run dev` uses `--address`) |
| `--origin` | `SHELTER_ORIGIN` | `http://127.0.0.1:7070` | Public server origin used for OAuth callbacks |
| `--auth-key` | `SHELTER_AUTH_KEY` | `<data>/auth.key` | 64-hex-char (32-byte) auth master key; generated if omitted |
| `--github-client-id` | `GITHUB_CLIENT_ID` | *(unset)* | GitHub OAuth App client ID |
| `--github-client-secret` | `GITHUB_CLIENT_SECRET` | *(unset)* | GitHub OAuth App client secret |
| `--admin-github-logins` | `SHELTER_ADMIN_GITHUB_LOGINS` | `""` | Comma-separated GitHub logins; the first account that signs in with each becomes an admin |
| `--trusted-proxies` | `SHELTER_TRUSTED_PROXIES` | `127.0.0.0/8,::1` | Reverse proxies whose `X-Forwarded-For` names the client, for the [sign-in limits](docs/operations.md#sign-in-limits) and the download limits of hosted sites |
| `--sites-listen`, `--preview-domain`, `--site-domain` | `SHELTER_SITES_LISTEN`, `SHELTER_PREVIEW_DOMAIN`, `SHELTER_SITE_DOMAIN` | *(unset)* | Listen address and domains of [hosted static sites](docs/operations.md#hosted-sites): all three, or none |
| `--apps-memory-mib` | `SHELTER_APPS_MEMORY_MIB` | *(unset)* | Memory in MiB for [apps](docs/operations.md#apps), at least 768; each one that runs takes 768. Without it, the server runs none |
| `--apps-network` | `SHELTER_APPS_NETWORK` | `false` | Lets apps reach the hosts that their projects allow, [from the address of this server](docs/operations.md#the-network-of-apps) |
| `--apps-data-mib` | `SHELTER_APPS_DATA_MIB` | *(unset)* | Disk space in MiB for the [stored data](docs/operations.md#stored-data) of apps, at least 2048; each app in production takes 1024 of three quarters of it. Without it, apps store nothing |
| `--s3-bucket`, `--s3-endpoint`, `--s3-region` | `SHELTER_S3_BUCKET`, `SHELTER_S3_ENDPOINT`, `SHELTER_S3_REGION` | *(unset)*, *(unset)*, `us-east-1` | Store pack files and clone snapshots in S3 (uses `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`). That user has to be allowed to list the bucket, and to read, write and delete in it |
| `--ci-vmm`, `--ci-image` | `SHELTER_CI_VMM`, `SHELTER_CI_IMAGE` | *(unset)* | Paths to the Playpen VMM binary and CI guest image |
| `--ci-cpus`, `--ci-memory-mib` | `SHELTER_CI_CPUS`, `SHELTER_CI_MEMORY_MIB` | `2`, `4096` | Virtual CPUs (1 to 16) and memory in MiB (at least 512) of each CI virtual machine |
| `--ci-check-timeout-secs` | `SHELTER_CI_CHECK_TIMEOUT_SECS` | `300` | Time limit for the builds and checks of a CI job |
| `--ci-cgroup` | `SHELTER_CI_CGROUP` | `off` | `off`, `self` or the path of a delegated cgroup that limits CI virtual machines ([setup](docs/operations.md#cgroups)) |
| `--ci-build-cache-mib`, `--ci-public-cache-mib` | `SHELTER_CI_BUILD_CACHE_MIB`, `SHELTER_CI_PUBLIC_CACHE_MIB` | `20480`, `20480` | Disk budgets for what trunk jobs built and for downloaded dependencies, in MiB; `0` turns a cache off |
| `--ci-debug-sessions`, `--ci-debug-sessions-per-user` | `SHELTER_CI_DEBUG_SESSIONS`, `SHELTER_CI_DEBUG_SESSIONS_PER_USER` | `4`, `2` | [Debug virtual machines](docs/operations.md#debugging-failed-builds) at the same time, in all and per user; `0` turns them off |
| `--ci-debug-idle-secs`, `--ci-debug-session-secs` | `SHELTER_CI_DEBUG_IDLE_SECS`, `SHELTER_CI_DEBUG_SESSION_SECS` | `900`, `7200` | When a debug virtual machine stops: unused for this long, and in any case |
| `--ci-debug-snapshot-mib`, `--ci-debug-snapshot-secs` | `SHELTER_CI_DEBUG_SNAPSHOT_MIB`, `SHELTER_CI_DEBUG_SNAPSHOT_SECS` | `16384`, `7200` | Disk budget in MiB for the state of failed builds, and how long it is kept; `0` MiB keeps none |
| `--max-pack-mib`, `--max-inline-pack-mib` | `SHELTER_MAX_PACK_MIB`, `SHELTER_MAX_INLINE_PACK_MIB` | `1024`, `8` | Pack size limits in MiB |
| `--upload-quota-gib` | `SHELTER_UPLOAD_QUOTA_GIB` | `128` | What one user may have uploaded that no push published yet, in GiB |
| `--max-index-mib` | `SHELTER_MAX_INDEX_MIB` | a fifth of the memory after the caches | Limit in MiB of the memory for the commits and the object list of one project, which the server [keeps in memory](docs/operations.md#limits-of-a-push) |
| `--clone-cache-mib`, `--cache-mib` | `SHELTER_CLONE_CACHE_MIB`, `SHELTER_CACHE_MIB` | `256`, `512` | Full-clone cache and shared object cache budgets in MiB |
| `--project-idle-secs`, `--compact-min-packs` | `SHELTER_PROJECT_IDLE_SECS`, `SHELTER_COMPACT_MIN_PACKS` | `600`, `32` | Idle unload timeout and automatic pack compaction threshold |
| `--database-backup-minutes` | `SHELTER_DATABASE_BACKUP_MINUTES` | `60` | Minutes between two [backups of the database](docs/operations.md#backups-of-the-database) in the store; `0` makes none |
| `--shutdown-secs` | `SHELTER_SHUTDOWN_SECS` | `30` | How long the server may take to stop after SIGTERM ([docs](docs/operations.md#stopping-and-restarting)) |

### Maintenance subcommands

`shelter-server` includes a few admin subcommands for storage cleanup and API tokens:

```sh
shelter-server prune <owner/name>                       # remove unreachable objects
shelter-server unpin --project <owner/name> <commit>... # release pinned commits before prune
shelter-server clear-build-cache <owner/name>           # drop what trunk CI jobs saved for later jobs
shelter-server adopt-store                              # tie the stored files to this database (docs/storage.md)
shelter-server backups                                  # list the backups of the database
shelter-server backups delete                           # delete them, and with them what prune removed
shelter-server restore [--apply]                        # get a lost server back from its backups (docs/operations.md)
shelter-server reset-secrets                            # what to do if secrets.key is lost (docs/operations.md)
shelter-server token create --user <github-login>       # mint an API token
shelter-server token list --user <github-login>
shelter-server token revoke --user <github-login> <key>
shelter-server token confirm --user <github-login> <key> # let a token work again after a restore; or --all
```

## Documentation

- [docs/architecture.md](docs/architecture.md): system architecture and key design decisions
- [docs/cli.md](docs/cli.md): complete `shl` CLI guide
- [docs/storage.md](docs/storage.md): pack storage, operation log, caches, compaction, and pruning
- [docs/operations.md](docs/operations.md): running Shelter in production, access control, tokens, sandbox CI, hosted sites, and upgrades
- [docs/protocol/specification.md](docs/protocol/specification.md): normative Shelter protocol specification ([conformance vectors](conformance/README.md))
- [agent-docs/README.md](agent-docs/README.md): internal contributor and agent docs (database schema, auth, proposals, releases, Nix cache)

## License

Apache-2.0, see [LICENSE](LICENSE).
