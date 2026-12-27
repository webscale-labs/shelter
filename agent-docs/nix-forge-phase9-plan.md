# Shelter Phase 9 Plan: Hosted Static & Pausable MicroVM Deployments + Deep Nix UX

Date: 2026-12-26 · Status: Plan (continues [nix-forge-ux-plan.md](nix-forge-ux-plan.md); Phases 5–8 landed at Shelter `ouokkuok` and Playpen `f7e47b0`, with their gaps closed by the review fixes that follow them. Phase 9 builds on their effects, scratch, and debug code, so those fixes come first).

## Locked Decisions

| Topic | Decision |
| --- | --- |
| Routing & domains | **Custom domain per production deployment** + **wildcard subdomain for proposal previews** (`pr-<n>--<owner>-<project>.<SHELTER_PREVIEW_DOMAIN>`, with `*.localhost` dev fallback). |
| TLS termination | Shelter routes by `Host` header on a dedicated deploy listener (`SHELTER_DEPLOY_LISTEN`, or main listener in dev) and exposes a **Caddy `on_demand_tls` ask endpoint** (`GET /api/v1/deploy/tls-ask?domain=...`) validating registered custom prod domains and active preview subdomains. |
| Configuration split | **Repo declares non-secret deploy spec** (`flake.nix` `shelterDeploy` or `shelter.toml`: kind `static` / `microvm`, flake output attr, port, healthcheck path, SPA fallback); **Project Settings controls privileged policy** (enable toggle, custom prod domain, public/private toggle, CPU/RAM caps, pause/snapshot idle timers, persistent `/data` toggle, secrets & egress bindings). |
| Private repo access control | **Private repo previews require Shelter auth** (short-lived signed ticket handoff to an HttpOnly cookie scoped strictly to the preview host); **production has an explicit Public toggle** so a private repo can serve a public site/app. |
| State & secrets isolation | **Opt-in persistent `/data` RW mount for production**; **proposal previews always get fresh ephemeral `/data`** and only receive secrets explicitly marked preview-safe. |
| Proposal auto-deploy guard | **Auto-deploy a commit only when a project collaborator/maintainer pushed it**. The proposal's author is not enough, because every reader can push to a bookmark that isn't protected. Any other commit requires a **one-click maintainer "Approve preview"**, which covers **that commit only**: a later push goes back to `pending_approval` and the preview keeps serving the approved commit. |
| Bundled single-repo Nix UX | Exclusive Retained Closure Size · One-click & Agent FOD Hash Auto-Fix + `tree-sitter-nix` AST rewrites · NixOS Option Provenance · macOS Remote Linux Builder (`ssh-ng://`) · `nixosTest` structured timeline & README SVG badges. |

---

## Suggested Sub-Phase Order

- **Phase 9A — Hosted Static Deployments & Routing Foundation:** Deploy spec parser, Project Settings & custom domain registry, Caddy `tls-ask` endpoint, Host-header router, auth ticket handoff for private previews, content-addressed static file server from the binary cache, Proposal preview card & Production Deployments UI.
- **Phase 9B — Pausable MicroVM Deployments (Previews + Production):** Playpen closure-mounted service VM wrapper, wake-on-request HTTP/WebSocket reverse proxy over `sandbox.connect_port(port)`, two-tier scale-to-zero (`pause()` → `snapshot()`/stop), crash-safe persistent `/data` handling, atomic blue/green prod swap + 1-click rollback, live logs & Ghostty console.
- **Phase 9C — High-Leverage Single-Repo Nix UX:** Exclusive Retained Closure Size (dominator tree), FOD Hash Auto-Fix + `tree-sitter-nix` AST edits, NixOS Option Provenance, and `nixosTest` structured timeline + SVG badges.
- **Phase 9D — macOS Remote Linux Builder (`ssh-ng://`):** Authenticated `ssh-ng` Nix remote-builder endpoint backed by ephemeral Playpen VMs, wired automatically into `shl nix build --remote` / `nix.conf` snippet.

---

## Phase 9A: Hosted Static Deployments & Routing Foundation

### 9A.1 Repo Deploy Spec (`shelter.toml` / `flake.nix` `shelterDeploy`)
- Add `src/server/deploy_spec.rs`:
  - Parses an optional `shelter.toml` at repo root (fast static read without booting a VM) and/or an optional `shelterDeploy` manifest section emitted by `playpen/nix/scripts/lib/manifest.nix`:
    ```toml
    [deploy]
    kind = "static"          # or "microvm"
    output = "packages.x86_64-linux.site"   # or "apps.x86_64-linux.server"
    spa_fallback = true      # static only: serve index.html on 404
    port = 8080              # microvm only
    health_path = "/healthz" # microvm only
    ```
  - Strictly validates output attribute syntax, port (`1024..=65535`), relative `health_path`, and optional response headers (allowlisted safe headers like `Cache-Control`, `Content-Security-Policy`—never `Set-Cookie` or CORS wildcards overriding auth).
  - Repo spec can **never** grant itself custom domains, extra RAM/CPU, secrets, egress hosts, or public visibility—all privileged settings live strictly in SQLite (`project_hosted_deploy_settings`).

### 9A.2 Database Schema & Project Settings (`src/server/hosted_deploy.rs`)
- New tables (synced via `db::sync_schema`):
  - `project_hosted_deploy_settings`:
    - `project_id TEXT PRIMARY KEY`, `enabled INTEGER`, `kind TEXT` (`'static' | 'microvm'`), `output_override TEXT`, `prod_domain TEXT UNIQUE` (lowercased, validated FQDN, never matching Shelter's own host or preview suffix), `prod_public INTEGER NOT NULL DEFAULT 0`, `preview_enabled INTEGER NOT NULL DEFAULT 1`, `memory_mib INTEGER NOT NULL DEFAULT 512`, `vcpus INTEGER NOT NULL DEFAULT 1`, `idle_pause_secs INTEGER NOT NULL DEFAULT 60`, `idle_snapshot_secs INTEGER NOT NULL DEFAULT 600`, `prod_always_on INTEGER NOT NULL DEFAULT 0`, `persistent_data INTEGER NOT NULL DEFAULT 0`, `persistent_data_quota_mib INTEGER NOT NULL DEFAULT 1024`, `updated_at INTEGER`.
  - `hosted_deployments`:
    - `id INTEGER PRIMARY KEY AUTOINCREMENT`, `project_id TEXT`, `env_kind TEXT` (`'production' | 'preview'`), `proposal_id TEXT`, `proposal_number INTEGER`, `commit_id TEXT`, `host TEXT UNIQUE`, `kind TEXT` (`'static' | 'microvm'`), `output_attr TEXT`, `system TEXT`, `store_path TEXT`, `nar_hash TEXT`, `state TEXT` (`'pending_approval' | 'building' | 'starting' | 'running' | 'paused' | 'snapshotted' | 'static_ready' | 'failed' | 'stopped'`), `active INTEGER NOT NULL DEFAULT 0`, `snapshot_dir TEXT`, `last_request_at INTEGER`, `last_error TEXT`, `created_at INTEGER`, `updated_at INTEGER`, `expires_at INTEGER`.
- **Per-secret preview scoping:** Add `allow_in_previews INTEGER NOT NULL DEFAULT 0` column on `project_secrets` (additive migration) so production secrets are **never** injected into proposal microVMs unless explicitly opted in.

### 9A.3 Host-Header Router, Caddy `tls-ask` & Private Auth Handoff (`src/server/deploy_proxy.rs`)
- **Dedicated listener (`SHELTER_DEPLOY_LISTEN`, e.g. `:8081`) + dev fallback:**
  - In production, Caddy (or any reverse proxy) routes `*.<SHELTER_PREVIEW_DOMAIN>` and custom prod domains to `SHELTER_DEPLOY_LISTEN` (keeping deployment traffic isolated from Shelter's app cookies and API routes).
  - In local dev (`*.localhost`), Shelter's main Axum router checks the `Host` header first: if it matches a hosted deployment host (and not Shelter's primary `origin` host), it dispatches to `deploy_proxy::handle`.
- **Caddy `on_demand_tls` ask endpoint:**
  - `GET /api/v1/deploy/tls-ask?domain=<host>` (optionally guarded by `SHELTER_TLS_ASK_SECRET` header or loopback-only bind):
    - Returns `200 OK` iff `<host>` is either an active registered `prod_domain` for an enabled project OR a valid active `hosted_deployments.host` preview subdomain under `SHELTER_PREVIEW_DOMAIN`.
    - Returns `404 Not Found` for everything else (preventing cert-issuance DoS against arbitrary subdomains).
- **Private deployment auth handoff (separate origin, zero Shelter cookie leakage):**
  - If the deployment is not public (`prod_public == 0` on a private repo, or any preview of a private repo):
    1. Browser hits `https://pr-42--alice-app.preview.example/dashboard` without a valid host-scoped `_shl_deploy_auth` HttpOnly cookie.
    2. `deploy_proxy` redirects to `https://<shelter-origin>/api/v1/deploy/auth?host=<host>&next=<path>`.
    3. Shelter checks the user's normal session + `access::readable` on the project. If allowed, mints a single-use 30-second HMAC/DB ticket bound to `(user_id, deployment_host)` and redirects back to `https://<host>/_shelter/auth-callback?ticket=...&next=...`.
    4. `deploy_proxy` consumes the ticket and sets an `HttpOnly; Secure; SameSite=Lax` cookie scoped strictly to that single deployment host (TTL 8 hours, revocable if user loses project read access).

### 9A.4 Static File Server Directly from the Binary Cache
- When a static deployment's Nix output builds (trunk or approved proposal), Shelter extracts a compact directory index (or unpacks the NAR into `<data_dir>/static-deploys/<nar_hash>/`, deduplicated across identical outputs and cleaned up by GC when no active deployment references it).
- Serves files with strict path canonicalization (no symlink escape outside the store output), MIME detection, `ETag: "<nar_hash>-<path_hash>"`, `Cache-Control`, optional `spa_fallback` (`/index.html`), and `X-Content-Type-Options: nosniff`.
- **Proposal & Flake UI:**
  - Proposal header gets a live **"Preview"** pill (with URL, state badge, and for external contributors a **"Approve & deploy preview"** button for maintainers).
  - Flake page gets a **Deployments** card showing Production (custom domain, active commit, rollback list) and active Proposal Previews.

---

## Phase 9B: Pausable MicroVM Deployments (Proposals + Production)

### 9B.1 Playpen Additions (`playpen-nix`)
- Add `ServiceVm` in `playpen/crates/playpen-nix/src/service.rs` (built directly on `playpen::Sandbox`, `Runtime::restore`, `pause`, `resume`, `snapshot`, and `connect_port`):
  - **Preparation (`prepare_service_vm`):** Boots an offline or egress-allowlisted VM with the built Nix output's runtime closure imported into `/nix/store`, optional RW `/data` virtio-fs mount, optional host-side secret substitution (`EgressPolicy` from Phase 1), and memory/CPU cgroup limits.
  - **Clean pre-start warm snapshot (for stateful prod apps with `/data`):** Captures a snapshot *right after* `/nix/store` is populated and *before* the app opens mutable files on `/data`. That guarantees 100% SQLite/Postgres crash safety when scaling stateful production apps to 0 RAM (`SIGTERM` → flush `/data` → stop VM; next request restores the warm closure snapshot with `/data` attached and `exec`s the binary in ~100–250 ms).
  - **Post-ready running snapshot (for stateless previews & stateless prod):** Starts the app binary, waits until `sandbox.connect_port(port)` responds to `health_path` (2xx/3xx), and snapshots the already-running process directly—waking on request in **~30–100 ms** with zero app startup time.
  - **In-place `pause()` / `resume()`:** Used as Idle Tier 1 for *both* stateless and stateful VMs (~1–2 ms wake, keeps `/data` FDs consistent in RAM).
  - **Ring-buffered stdout/stderr capture:** Keeps the last 256 KiB of live app logs in memory + broadcast channel for streaming to Shelter's Deployment UI and CLI.

### 9B.2 Deployment Orchestrator & Wake-on-Request Reverse Proxy (`src/server/deploy_vm_manager.rs`)
- **In-memory supervisor (`DeployVmManager` on `AppState`):**
  - Tracks live/paused `ServiceVm` handles keyed by `deployment_id`, with global concurrency & RAM budgets (e.g., configurable `SHELTER_MAX_LIVE_DEPLOY_VMS`, LRU-evicting paused previews to disk snapshots when RAM pressure hits).
  - **Single-flight wake lock per `deployment_id`:** If 20 concurrent HTTP requests hit a paused or snapshotted deployment simultaneously, exactly one `resume()` or `Runtime::restore()` runs while the other 19 wait on a `tokio::sync::Notify` and then all proxy cleanly—never double-booting.
  - **HTTP/1.1 + WebSocket streaming proxy:** Opens a fresh vsock connection per request via `sandbox.connect_port(port)`, forwards headers (`Host`, `X-Forwarded-For`, `X-Forwarded-Proto`, `X-Request-Id`), strips `_shl_deploy_auth` before forwarding to untrusted guest code so apps never see Shelter's auth cookie, and handles `Upgrade: websocket` and `text/event-stream` transparently.
  - **Idle reaper (every 15 s):**
    - `running` + idle > `idle_pause_secs` (unless `prod_always_on`) → `sandbox.pause()` (`state = 'paused'`).
    - `paused` + idle > `idle_snapshot_secs` → stateless: `snapshot()` + stop (`state = 'snapshotted'`); stateful `/data`: graceful `SIGTERM` (10 s grace) + stop (`state = 'snapshotted'`, keeping warm closure snapshot).
    - Proposal merged/closed or expired → stop VM, delete preview snapshot, mark `stopped`.
- **Atomic Production Swaps & 1-Click Rollback:**
  - On trunk push: build output → boot new VM (staging) → pass `health_path` check → atomically flip `active = 1` in SQLite & swap `DeployVmManager`'s route table → gracefully drain & pause/snapshot the old production deployment (retaining the last 3 production snapshots for instant 1-click rollback).
  - For stateful `/data` production deploys: enforce a strict single-writer handoff during the brief drain window so two live VMs never mount the same RW `/data` directory concurrently.
- **UI & CLI:**
  - Deployment detail drawer/page: live status (`Running` / `Paused · ~1 ms wake` / `Snapshotted · 0 B RAM`), live streaming logs, manual **Wake / Pause / Restart / Rollback** buttons, and maintainer **Open Ghostty Console** (reusing Phase 6's `ghostty-web` terminal pane).
  - CLI: `shl deploy status`, `shl deploy logs [prod|pr-N] [-f]`, `shl deploy rollback <id>`.

---

## Phase 9C: High-Leverage Single-Repo Nix UX

### 9C.1 Exclusive Retained Closure Size (Dominator Tree)
- **Backend (`src/server/nix_diff.rs`):**
  - Given `ClosureSnapshot` (which already stores `ClosureEntry.references`), compute for every store path `u` its **exclusive retained set**: the set of paths reachable from `root` ONLY through `u` (computed cleanly via a standard dominator tree from `root` in O(V·E) — bounded by `MAX_CLOSURE_ENTRIES = 2048`).
  - Extend `ClosureNodeView` with `exclusive_size: i64` and `exclusive_count: i64` (including `u` itself).
- **UI (`src/components/ci/closure-explorer.tsx`, `src/components/proposals/nix-impact.tsx`):**
  - Add sort toggle: **Self size** vs. **Exclusive retained size ("If dropped")**.
  - Render inline hint on top heavyweights: *"Dropping `graphviz` removes 43 paths and saves **187 MiB**."*

### 9C.2 One-Click & Agent FOD Hash Auto-Fix + `tree-sitter-nix` AST Rewrites
- **FOD mismatch detector (`src/server/nix_fod_fix.rs`):**
  - Parses standard Nix fixed-output derivation hash mismatch errors (`specified: sha256-...` / `got: sha256-...` + derivation name) from failed CI / scratch logs.
  - Uses `tree-sitter-nix` (already a direct dependency of `shelter-server`) to locate exact string-literal spans matching `specified` (or `lib.fakeHash` / `sha256-AAAA...=`) in `flake.nix` and `*.nix` files at that commit.
  - Exposes structured `fod_mismatches: Vec<FodHashMismatch>` (`drv_name`, `specified`, `got`, `file_path`, `line`) on `GET .../failure-context` (so MCP/CLI agents fix hashes in 1 turn without booting a VM) and a one-click **"Apply new hash"** button on failed proposals and `/scratch/[id]` (calling `file_edit::save` or `edit_and_rerun_scratch`).
- **`tree-sitter-nix` AST rewrites for 8.1 `follows` cleanup:**
  - Upgrade `open_follows_cleanup_proposal` in `src/server/nix_ecosystem.rs` to also cleanly patch `flake.nix` using `tree-sitter-nix` byte-range edits when an unambiguous `inputs` attrset is present, committing both `flake.nix` and `flake.lock` together so future `nix flake update` runs stay deduplicated.

### 9C.3 NixOS Option Provenance (`definitionsWithLocations` + Priority Stack)
- **Playpen (`playpen-nix/src/session.rs`):**
  - Add `NixSession::eval_option_provenance(host, option_path)` running offline `nix eval` against `nixosConfigurations.<host>.options.<option_path>` to extract `{ type, default, description, value, highestPrio, definitionsWithLocations: [{ file, value }] }`.
- **Shelter (`src/server/nix_eval.rs`, `src/components/ci/flake-attr-inspector.tsx`, `src/components/ci/nix-options.tsx`):**
  - Map `/nix/store/<source-hash>-source/<relpath>` back to `/{owner}/{project}/code/{rev}/{relpath}` and pinned Shelter dependency store paths back to `/{dep_owner}/{dep_project}/code/{pinned_rev}/{relpath}` (reusing the same lockfile-pin resolver as SCIP).
  - Show priority badges (`mkForce` = 50, normal = 100, `mkDefault` = 1000) so developers see *which module won* and click straight to the defining file.

### 9C.4 Structured `nixosTest` Timeline & README SVG Badges
- **`nixosTest` log parser (`src/server/ci_test_timeline.rs`):**
  - Detects NixOS test driver lines (`starting all VMs`, `subtest: <name>`, `machine: must succeed: ...`, per-subtest durations & pass/fail) inside `BuildNode` logs and renders a structured collapsible subtest timeline in `src/components/ci/build-log.tsx`.
- **Dynamic SVG badges (`src/server/badges.rs` + `rest.rs`):**
  - Public/readable endpoints (cacheable with short `max-age=60`):
    - `GET /api/v1/projects/{owner}/{project}/badges/ci.svg`
    - `GET /api/v1/projects/{owner}/{project}/badges/closure.svg`
    - `GET /api/v1/projects/{owner}/{project}/badges/repro.svg`
    - `GET /api/v1/projects/{owner}/{project}/badges/cves.svg`
  - Add copyable Markdown badge snippet to the Flake page.

---

## Phase 9D: macOS Remote Linux Builder (`ssh-ng://`)

- **Why:** Lets macOS (`aarch64-darwin`) developers run `nix build .#nixosConfigurations.prod...` or `shl nix build --remote` natively while offloading `x86_64-linux` / `aarch64-linux` derivations transparently to Shelter's Playpen VMs and sharing the project's signed binary cache.
- **How it fits Shelter + Playpen:**
  - Add an opt-in embedded SSH server listener (`SHELTER_BUILDER_SSH_LISTEN`, e.g. `:2222`, using `russh`) authenticating users against their registered Shelter SSH keys (`signing_keys` table) with username `<owner>+<project>` (or `builder` with project-scoped token).
  - When `nix` connects over `ssh-ng://` and invokes `nix-daemon --stdio`:
    - Shelter verifies the user has write/collaborator access to the target project (and enforces per-user concurrency + build time/RAM quotas).
    - Boots (or grabs from warm pool) an offline Playpen VM with the project's read/write build cache attached and bridges the SSH channel's stdin/stdout directly to `nix-daemon --stdio` inside the guest over Playpen's exec stream.
    - On disconnect, flushes newly built derivations back to the project's build cache so subsequent CI runs and teammates benefit immediately.
  - CLI & UI:
    - `shl nix build [target] --remote` automatically passes `--builders "ssh-ng://<user>@<shelter-builder-host> x86_64-linux - 4 1 ..."` + Shelter's binary cache flags.
    - Flake page shows a 1-click copyable `nix.conf` / `--builders` snippet when the remote builder listener is enabled.

---

## Security & Operational Guardrails

- **Origin isolation:** Hosted deployments never share an origin with Shelter's main app; `deploy_proxy` always strips `_shl_deploy_auth` before forwarding to guest VMs.
- **Single-writer `/data` invariant:** Production deployments with persistent `/data` enforce an exclusive lock so two VMs never mount the same RW `/data` directory simultaneously during blue/green swaps or restarts.
- **Untrusted proposal containment:** A commit that no collaborator pushed stays in `pending_approval` until a maintainer approves that exact commit ID (`hosted_deployments.commit_id`); approval never carries over to a later push. Even approved previews get `Network::None` by default, zero production secrets (only `allow_in_previews = true` secrets), ephemeral `/data`, strict cgroup RAM/CPU limits, and aggressive idle snapshotting.
- **Private inputs:** A deployment can serve content of a private flake input. A preview is shown only to viewers who may see the CI output of its commit (`ci_shelter_pins::may_see_ci_output`), and making production public requires the maintainer to confirm each private input by name.
- **Access is re-checked:** The `_shl_deploy_auth` cookie names a user and a host. The proxy checks that the user can still read the project on each request (cached for at most a minute) and closes open WebSockets when access ends.
- **Remote builder isolation:** Every `ssh-ng://` builder session runs inside a fresh Playpen microVM (`Network::None`), never on the host's own `/nix/store`.
