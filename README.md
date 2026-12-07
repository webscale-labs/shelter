# Shelter

Shelter is a self-hosted Jujutsu-native code forge for hosting, collaborating on, and building software.

Unlike Git forges that treat [Jujutsu (`jj`)](https://jj-vcs.dev) as a Git client, Shelter speaks its own Jujutsu-native sync protocol: it indexes change IDs across rewrites, stores conflicted commits and bookmarks as ordinary data, and applies fetches with `jj` semantics — while still exposing read-only Git Smart HTTP for CI, package managers, and plain `git` users.

## Features

- **Jujutsu-native hosting & sync** — Custom HTTP/protobuf sync protocol (`shelter.v1`) with content-addressed pack storage (local disk or S3), linearizable atomic pushes, and cached full clones.
- **`shl` CLI** — A complete `jj` 0.44 binary extended with Shelter commands (`shl clone`, `shl fetch`, `shl push`, `shl pr`, `shl project`, `shl remote`, `shl server`, `shl auth`, `shl key`), compatible with stock `jj` 0.44 in the same workspace.
- **Proposals & merge groups** — Review named bookmarks or anonymous proposal-owned refs (`pr-N`), split stacks into merge groups with cut points, track inline diff comments across rewrites, and let the server auto-rebase remaining groups on partial merges.
- **Code, changes, issues & releases** — Browse files, symbols, diffs, and conflict regions; track issues with full-text search and `⌘K` / `Ctrl+K` navigation; publish immutable releases with deterministic `.tar.gz` source archives and pinned Nix package downloads.
- **Nix flakes, sandboxed CI & binary cache** — Inspect `flake.nix` and `flake.lock`, run sandboxed Nix CI checks inside [Playpen](https://github.com/webscale-labs/playpen) VMs on proposals and trunk pushes, and serve a signed per-project Nix binary cache from passing trunk builds.
- **Access control & signing** — Invite-only GitHub OAuth2 web sign-in, device-flow API tokens for CLI and Git access, SSH commit signature verification, and configurable trunk protection rules.
- **Read-only Git Smart HTTP** — Clone and fetch any project with plain `git` (protocol v1 and v2, including `--depth` shallow clones).

## Workspace layout

| Path | Package | Binary | Role |
| --- | --- | --- | --- |
| `.` (`src/`) | `shelter-server` | `shelter-server` | Rust + React web app (built on Treat), sync protocol, REST API, Git Smart HTTP, sandboxed CI, and Nix binary cache |
| `crates/shelter-proto` | `shelter-proto` | — | Wire protobuf types, Git object encoding/decoding, pack format, and shared object planner |
| `crates/shelter-cli` | `shelter-cli` | `shl` | `jj-cli` 0.44 with Shelter commands |

## Getting started

### Prerequisites

- [Nix](https://nixos.org/) with flakes enabled
- Node.js / `npm`
- Local checkouts of both `shelter` and `treat-rewrite`

### Setup & local development

Do not run `npm install` or `bun install` before `npm run setup` — setup builds and packs local Treat tarballs into `.treat-local/`.

```sh
npm run setup -- /absolute/path/to/treat-rewrite
npm run dev
```

Open `http://127.0.0.1:3000`. The Shelter sync protocol is served under `/api/shelter/v1` and the JSON REST API under `/api/v1`.

To enable web sign-in locally, create a GitHub OAuth App with callback URL `http://127.0.0.1:3000/sign-in/github/callback` and export:

```sh
export SHELTER_ORIGIN=http://127.0.0.1:3000
export GITHUB_CLIENT_ID=<your-client-id>
export GITHUB_CLIENT_SECRET=<your-client-secret>
export SHELTER_ADMIN_GITHUB_LOGINS=<your-github-username>
```

You can pass a custom address or server flags to `npm run dev`:

```sh
npm run dev -- --address 127.0.0.1:3100 --data /tmp/shelter-data
```

### Nix dev shell & sandboxed CI guest

The repository is a Nix flake providing Treat's development shell and the Playpen CI guest:

```sh
nix develop                                 # enter the dev shell (rustc, pinned Bun, tools)
nix build .#ci-guest.vmm .#ci-guest.image   # build the sandboxed CI runner and image
```

To enable sandboxed CI in the server, pass the built paths via `--ci-vmm` / `SHELTER_CI_VMM` and `--ci-image` / `SHELTER_CI_IMAGE`.

### Common development commands

```sh
npm run gen              # regenerate Treat TypeScript bindings
npm run check            # sync bindings and typecheck TypeScript
npm run build            # release-profile build of shelter-server
npm start                # run target/release/shelter-server with the local runtime
cargo test --workspace   # run protocol, server, and CLI tests
scripts/e2e.sh           # end-to-end test with shl, stock jj, and git
```

## Using the CLI

Build `shl` and add it to your `PATH`:

```sh
cargo build -p shelter-cli
export PATH="$PWD/target/debug:$PATH"
```

Register a server, sign in, create a project, and push:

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

Wherever a command takes a project reference, it accepts a full URL (`https://shelter.example.com/alice/demo`), `ALIAS:PATH` (`local:alice/demo`), or a bare `owner/name` on the default server.

### Using Shelter from stock `jj`

Because `shl` uses jj's Git backend and matches `jj` 0.44's repository format, you can keep using stock `jj` 0.44 locally and invoke Shelter commands as `jj shl …` by adding these aliases to your `jj` user config (`jj config edit --user`):

```toml
[aliases]
shl = ["util", "exec", "--", "sh", "-c", 'if [ -n "$JJ_WORKSPACE_ROOT" ]; then exec shl -R "$JJ_WORKSPACE_ROOT" "$@"; else exec shl "$@"; fi', "jj shl"]
shelter = ["shl"]
```

See [docs/cli.md](docs/cli.md) for the full command reference.

## Read-only Git access

Every project is also served as a read-only Git repository over Smart HTTP (v1 and v2). Bookmarks map to branches, tags to tags, and the default bookmark to `HEAD` (conflicted refs are omitted):

```sh
git clone https://shelter.example.com/alice/demo.git
git clone --depth 1 https://shelter.example.com/alice/demo.git
```

Authenticate with any username and a Shelter API token as the password. `git push` is disabled — push with `shl push`.

## Project Nix binary cache

Each project serves a signed Nix binary cache populated by passing trunk CI builds. Add it to your Nix configuration using the public key logged by `shelter-server` at startup (`nix-cache.key` in `--data`):

```nix
nix.settings.substituters = [ "https://<host>/api/v1/projects/<owner>/<name>/nix-cache" ];
nix.settings.trusted-public-keys = [ "shelter-cache:<public-key>" ];
```

Private caches authenticate with a Shelter API token via Nix's `netrc-file` (`machine <host> password <token>`).

## Server configuration & operations

`shelter-server` accepts CLI flags or matching environment variables:

| Flag | Environment variable | Default | Description |
| --- | --- | --- | --- |
| `--data` | `SHELTER_DATA` | `./shelter-data` | Directory for `shelter.db`, `assets/` (when not using S3), `jj/` read cache, and generated keys |
| `--listen` | `SHELTER_LISTEN` | `127.0.0.1:7070` | Listen address (`npm run dev` uses `--address`) |
| `--origin` | `SHELTER_ORIGIN` | `http://127.0.0.1:7070` | Public server origin used for OAuth callbacks |
| `--auth-key` | `SHELTER_AUTH_KEY` | `<data>/auth.key` | 64-hex-char (32-byte) auth master key; generated if omitted |
| `--github-client-id` | `GITHUB_CLIENT_ID` | *(unset)* | GitHub OAuth App client ID |
| `--github-client-secret` | `GITHUB_CLIENT_SECRET` | *(unset)* | GitHub OAuth App client secret |
| `--admin-github-logins` | `SHELTER_ADMIN_GITHUB_LOGINS` | `""` | Comma-separated GitHub logins granted initial admin access |
| `--s3-bucket`, `--s3-endpoint`, `--s3-region` | `SHELTER_S3_BUCKET`, `SHELTER_S3_ENDPOINT`, `SHELTER_S3_REGION` | *(unset)*, *(unset)*, `us-east-1` | Store pack files and clone snapshots in S3 (uses `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`) |
| `--ci-vmm`, `--ci-image` | `SHELTER_CI_VMM`, `SHELTER_CI_IMAGE` | *(unset)* | Paths to the Playpen VMM binary and CI guest image |
| `--max-pack-mib`, `--max-inline-pack-mib` | `SHELTER_MAX_PACK_MIB`, `SHELTER_MAX_INLINE_PACK_MIB` | `1024`, `8` | Pack size limits in MiB |
| `--clone-cache-mib`, `--cache-mib` | `SHELTER_CLONE_CACHE_MIB`, `SHELTER_CACHE_MIB` | `256`, `512` | Full-clone cache and shared object cache budgets in MiB |
| `--project-idle-secs`, `--compact-min-packs` | `SHELTER_PROJECT_IDLE_SECS`, `SHELTER_COMPACT_MIN_PACKS` | `600`, `32` | Idle unload timeout and automatic pack compaction threshold |

### Maintenance subcommands

`shelter-server` also ships subcommands for storage maintenance and token management:

```sh
shelter-server prune <owner/name>                       # remove unreachable objects
shelter-server unpin --project <owner/name> <commit>... # release pinned commits before prune
shelter-server token create --user <github-login>       # mint an API token
shelter-server token list --user <github-login>
shelter-server token revoke --user <github-login> <key>
```

## Documentation

- [docs/architecture.md](docs/architecture.md) — System architecture and key design decisions
- [docs/cli.md](docs/cli.md) — Complete `shl` CLI guide
- [docs/storage.md](docs/storage.md) — Pack storage, operation log, caches, compaction, and pruning
- [docs/operations.md](docs/operations.md) — Running Shelter in production, access control, tokens, and upgrades
- [docs/protocol/specification.md](docs/protocol/specification.md) — Normative Shelter protocol specification ([conformance vectors](conformance/README.md))
- [agent-docs/README.md](agent-docs/README.md) — Internal contributor & agent documentation (database schema, auth, proposals, releases, Nix cache)
