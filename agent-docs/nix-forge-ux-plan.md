# Shelter Nix Forge UX & Agent-First Debugging Plan

Date: 2026-12-26 · Status: Plan (continues [nix-forge-plan.md](nix-forge-plan.md) Phases 1–4; checked against Shelter `vsxpyqnl` and Playpen `4a2b2fc`).

Phases 1–4 gave Shelter the engine of a full Nix forge: host-side secret substitution, an SSH CA over a dedicated Playpen vsock port, Shelter/private inputs, pinned dependent proposals, Hercules CI effects + `deploy-rs`, scratch runs, SCIP indices, proposal CVE diffs, and scheduled reproducibility checks.

This plan (Phases 5–8) turns that engine into the best daily UX of any Nix source forge—for **both humans and coding agents**—by surfacing Phases 3–4 into everyday pages, adding **agent-first failed-build debug sessions** over Playpen snapshots, and building Nix-native workflows that only work when the forge owns the VCS (`jj`), the binary cache, and the microVMs.

## Where the code stands

- **Phases 3–4 backends are live, but several UX surfaces still live only in Settings or CLI/RPC:**
  - `src/server/scip_index.rs` already exposes `scip_file_occurrences`, `scip_definition`, and `scip_references` with cross-project `flake.lock` pin resolution, but `src/components/file-view.tsx` and `src/components/project-code.tsx` do not render SCIP ranges, hover docs, or cross-project jump links yet.
  - `src/server/ci_scratch.rs` already exposes scratch runs, `RecordingSinkServer` dry-run capture, and `rerun_scratch`, and `crates/shelter-cli/src/ci.rs` runs `shl ci run`, but there is no dedicated `/[owner]/[project]/scratch/[id]` workbench page yet.
  - `src/server/ci_effects.rs`, `src/server/ci_repro.rs`, and `src/server/ci_cve.rs` persist effect logs/secret audits, NAR diffs (`diff_nars`), and CVE findings, but the Flake page (`src/components/project-flake.tsx`) and Commit pages do not yet show Deployments/Effects, Reproducibility, or Trunk CVE views.
  - `crates/shelter-runner/src/worker.rs` does not yet claim and execute `RunnerJobKind::Effect` jobs (minting single-use certs via `POST /api/v1/runner/jobs/{id}/ssh-cert` and booting Playpen with `enable_ssh_agent = true`).
- **Existing Nix UI components are strong foundations to extend, not duplicate:**
  - `src/components/ci/build-log.tsx` already renders `@nix` internal-JSON `BuildGraph` nodes, cache hit-rate %, and clickable `file:line` & `.drv` links. However, `BuildGraphReducer` (`playpen/crates/playpen-nix/src/build_graph.rs`) tracks only a single current `phase` per node rather than per-phase log slices and durations, and there is no critical-path waterfall view.
  - `src/components/proposals/nix-impact.tsx` already shows `EvalCostView` (allocated bytes, thunks, function calls vs. trunk), lock diffs, closure diffs, drv diffs, pinned proposals, and CVE diffs—missing eval wall-clock duration, causal rebuild chains, and semantic NixOS system diffs.
  - `src/components/project-flake-inputs.tsx` already has List/Tree view and static duplicate-input detection with copyable `follows` / Tack `[all_follow]` snippets—missing a one-click server-authored `follows` proposal and a cross-repo reverse-dependency ("Used by") graph.
  - `src/components/project-flake-outputs.tsx` already shows cached store paths and sizes—missing automatic `devShells` input caching and zero-config `shl dev` / `shl run` substituter + netrc wiring.
- **Playpen already has almost every primitive needed for agent-first debugging:**
  - `Sandbox` (`playpen/crates/playpen/src/sandbox.rs`) already provides `snapshot()`, `fork()`, `Runtime::restore()`, `pause()`, `resume()`, `exec()` (structured non-PTY or PTY), and `resource_usage()`.
  - `GuestClient` (`playpen/crates/playpen/src/guest.rs`) already provides native vsock `read_file`, `read_file_limited`, `write_file`, `stat`, `read_dir`, `mkdir`, `remove`, `rename`, `resize`, and `signal`.
  - Gaps in Playpen: `nix/scripts/check.sh` does not pass `--keep-failed`; `NixSession` (`playpen-nix/src/session.rs`) has no failure snapshot export or debug VM wrapper; snapshots are x86_64-only (`crates/playpen/src/cpu.rs:33-35`).

## Suggested order

- **Phase 5 — Finish the Glass:** Surface Phases 3–4 in Code, Scratch, Flake, and Commit pages, plus wire remote runner effect execution.
- **Phase 6 — Agent-First Failed-Build Debug Sessions:** Playpen failure snapshots + structured debug API + job-scoped `shld_` tokens + `shl ci debug` + built-in MCP server + browser terminal & "Debug with Agent" UI.
- **Phase 7 — Deep Nix Review, Build Intelligence & Zero-Friction Onboarding:** Per-phase build logs & critical-path waterfall, causal "why did this rebuild?", semantic NixOS diffs & Fleet view, automatic `devShell` caching, and `shl dev` / `shl run`.
- **Phase 8 — Ecosystem Graph, Automated Bisect, Live Eval & Supply-Chain Trust:** Reverse-dependency graph & one-click `follows` proposals, smarter scheduled lock updates, automated Nix bisect, sandboxed live flake attribute inspector, and Release SBOMs & reproducibility attestations.

---

## Phase 5: Finish the Glass (Surface Phases 3–4 + Remote Effect Runner)

Make everything built in Phases 3–4 visible and delightful where developers already work, instead of hiding it inside Project Settings.

### 5.1 Inline SCIP code navigation (`FileView`, `ProjectCode`, Command Palette)

**What users get:** Hovering or clicking identifiers in `FileView` (`src/components/file-view.tsx`) shows SCIP documentation, jumps to the definition within the same repo or across a pinned Shelter dependency at its exact `flake.lock` commit, and opens a Find References drawer—gracefully falling back to tree-sitter `symbols.rs` when no SCIP index exists (including Nix files).

**How it fits the code:**
- Add a lightweight overlay/decoration layer beside `PierreFile` in `src/components/file-view.tsx` (keyed by line/column offsets from `scip_file_occurrences`). Keep `FileView`'s zero-layout-shift guarantee intact by hydrating SCIP occurrences asynchronously after the file renders.
- On click or `F12`/popover action, call `scip_definition` (`src/server/scip_index.rs`):
  - Same-project match → navigate to `/{owner}/{project}/code/{rev}/{path}#L{line}`.
  - Cross-project match → navigate to `/{dep_owner}/{dep_project}/code/{pinned_commit}/{path}#L{line}` with a banner/breadcrumb ("Jumped from `web` (`flake.lock` pin) · Back").
  - Nearest-indexed-ancestor fallback → show a subtle badge ("Index from ancestor `<short_id>`") so line drift is transparent.
- Wire a **References** tab/drawer into `src/components/project-code.tsx` backed by `scip_references`.
- Add `#symbol` search to `src/components/shell/command-palette.tsx` backed by a bounded symbol-prefix search endpoint on `scip_index.rs` (scanning the commit's compact index manifest, not SQLite occurrence rows).

### 5.2 Dedicated Scratch Run Workbench (`/{owner}/{project}/scratch/[id]`)

**What users get:** Clicking the link printed by `shl ci run` (or launching a scratch run from the browser) opens a focused two-pane workbench:
- **Left pane:** Editable file tree & editor (defaulting to `flake.nix`, switchable to any text file in the scratch commit) with a **Run again** button (calling `rerun_scratch`) and a toggle for `--effects` (dry-run).
- **Right pane:** Live-streaming `BuildLog`, dry-run **Recorded HTTP requests** table (from `RecordingSinkServer`), and the run's revision chain (scratch v1 → v2 → v3).
- **Top bar actions:**
  - **Copy `jj` restore command** (`shl fetch && jj restore --from <commit>`).
  - **Promote to Proposal** — creates an open proposal (or anonymous `pr-N` source) directly from the passing scratch commit via `proposals/service.rs`.
  - **Debug failure** (wired in Phase 6) when the scratch run fails.

**How it fits the code:**
- New route `src/routes/[owner]/[project]/scratch/[id]/page.tsx` and client workbench `src/components/ci/scratch-workbench.tsx`.
- Only the scratch run's owner (or a project maintainer, read-only) may view it; hidden scratch refs stay excluded from `git-upload-pack`, `shelter_clones`, and permanent prune pins.

### 5.3 Flake & Commit Dashboards: Deployments, Reproducibility & Trunk CVEs

**What users get:**
- **Deployments / Effects section** on the Flake page (when the flake defines `herculesCI` effects or deploy bookmarks) and compact badges on Commit / Bookmark rows:
  - Per-bookmark timeline: running, passed, failed, superseded, and next scheduled run countdown (`ci_schedules`).
  - Per-effect detail card: live/final log, duration, target hosts contacted, secrets used (from Playpen's credential-use audit counters and the SSH agent's sign log), explicit warning banner if any `File`-kind secret entered the VM, manual **Re-run** (`retry_project_effect`), and **Rollback** (re-run the last known good commit's effect on that bookmark with confirmation).
- **Reproducibility view** on the Flake page (when enabled): per-output status (`reproducible`, `differs`, `failed`), last checked commit & timestamp, and an expandable **NAR File Diff viewer** showing added/removed/modified paths and byte deltas from `ci_repro::diff_nars` (plus NAR download links while within the 7-day retention window).
- **Trunk Security / CVE view** on the Flake page: full CVE inventory per trunk output (complementing the diff-only view on proposals), filterable by severity/package, with a one-click **"Copy `.vulnix.toml` whitelist entry"** snippet.

### 5.4 Remote Runner Effect Execution

Complete the remote-runner path for Phase 3 effects:
- Update `crates/shelter-runner/src/worker.rs` to handle `RunnerJobKind::Effect`:
  - Only claimed when the runner has server-side `trusted_for_effects = true` (already enforced by `ci_runner_api.rs`).
  - Generate an ephemeral ed25519 keypair in memory, call `POST /api/v1/runner/jobs/{id}/ssh-cert` on the lease token (capped at 1 cert per lease attempt), start `EphemeralSshAgent`, and boot a Playpen effects VM with `enable_ssh_agent = true` and the lease's placeholder `CredentialRule`s.
  - Stream logs and report credential/SSH audit hits back on completion.

---

## Phase 6: Agent-First Failed-Build Debug Sessions

When a CI check or scratch run fails, both **coding agents** and **humans** should be able to connect directly into the exact failed Nix build environment in seconds, iterate offline against the warm `/nix/store`, and export a verified patch—without push-and-pray commits, without scraping raw PTYs, and without exposing secrets or network access.

### Design Principles

1. **Structured API first, PTY alongside it.** Agents should never have to parse ANSI escapes, guess shell prompts, or base64-encode file edits through a terminal. Playpen's `Sandbox::exec` and `GuestClient` file RPCs give clean `{ exit_code, stdout, stderr }` and direct file read/write out of the box. Humans get an interactive WebSocket PTY on the exact same VM.
2. **Snapshot-on-failure, zero idle RAM.** Do not keep live VMs idling while waiting for someone to debug. Snapshot the failed VM once to disk (x86_64) with `--keep-failed` build dirs intact, close the build VM immediately, and restore on demand in ~30–100 ms. On aarch64 (or after snapshot expiry), transparently fall back to cold-booting a debug VM from the same commit + locked inputs + `--keep-failed`.
3. **Checkpoint & rewind.** Because a debug session is backed by `Sandbox::snapshot` / `Runtime::restore`, an agent can checkpoint before a speculative change and rewind in milliseconds if a hypothesis fails.
4. **Least privilege & strictly offline.** Debug VMs always run with `Network::None` and zero real credentials (failed effects use dry-run `RecordingSinkServer` only). External agents connect with short-lived, **job-scoped debug tokens (`shld_...`)** that can only inspect/debug that single failed job and export a patch or create a scratch run.

### 6.1 Playpen changes (`playpen-nix`)

- **Opt-in `--keep-failed` in `nix/scripts/check.sh` and `CheckOptions`:**
  - Add `CheckOptions { pub keep_failed: bool }` (or `check_streaming_with_options`) on `NixSession`. When `keep_failed` is true, pass `--keep-failed` to `nix build` / `nix flake check` so Nix preserves `/tmp/nix-build-<name>-0/` (including `env-vars`, build artifacts, and Cargo/CMake/pytest state) on derivation failure.
  - Add a small helper script `/bin/playpen-nix-debug-env <build-dir> -- <cmd...>` in `nix/nix-image.nix` that sources `<build-dir>/env-vars` in a clean bash subshell, `cd`s into the unpacked source subdir inside `<build-dir>`, and execs `<cmd...>`.
- **Capture & restore debug snapshots (`NixSession` → `DebugVm`):**
  - Add `NixSession::capture_debug_snapshot(&self, dest: &Path, max_bytes: u64) -> Result<DebugSnapshotMeta>` (x86_64 only; returns `UnsupportedArch` on aarch64) that discovers preserved `/tmp/nix-build-*` directories and saves a `playpen::Snapshot` (moving/persisting its files into `dest`) before the session closes.
  - Add `NixRunner::open_debug_vm(snapshot_or_spec, rw_workspace_dir) -> Result<DebugVm>`:
    - Restores the `Snapshot` with `/source` (RO, exact commit) and `/dependencies` (RO, exact locked sources) matching the snapshot mounts, and prepares a writable copy `/workspace` inside the guest (copied from `/source` on first attach or mounted via a dedicated RW virtio-fs slot when present on the template). Keeping `/source` strictly RO ensures `diff -ruN /source /workspace` is always exact and snapshot-mount invariants stay untouched.
    - Exposes structured methods delegating directly to `Sandbox` / `GuestClient`:
      - `exec(&self, ExecRequest)` (optional `drv_build_dir` to wrap via `playpen-nix-debug-env`, bounded stdout/stderr, timeout)
      - `read_file` / `write_file` / `list_dir` / `remove_file` (path-jailed to `/workspace` for writes; allows RO reads of `/workspace`, `/source`, `/tmp/nix-build-*`, and `/nix/store/*`)
      - `rebuild(&self, targets: &[&str])` (runs `nix build --offline --no-link` or `nix flake check --offline` against `path:/workspace`)
      - `checkpoint(&self)` / `reset(&self, checkpoint_id)` (using `Sandbox::snapshot` + `Runtime::restore`, bounded to e.g. 3 checkpoints per session)
      - `diff_workspace(&self)` (returns unified diff between `/source` and `/workspace`, capped at 4 MiB)
      - `spawn_pty(&self, cols, rows, drv_build_dir)` (returns a `Process` with PTY for human terminals)

### 6.2 Shelter Debug Session Manager & Job-Scoped Tokens (`src/server/ci_debug.rs`)

- **Failure snapshot storage:**
  - When a `proposal`, `trunk`, or `scratch` check fails (and the project or instance has debug snapshots enabled, on by default with a disk cap), capture the failure snapshot to `<data_dir>/debug-snapshots/<project_id>/<job_id>/` and record metadata in a new SQLite table `ci_debug_snapshots` (`job_id`, `project_id`, `commit_id`, `system`, `snapshot_dir`, `failed_drvs_json`, `build_dirs_json`, `size_bytes`, `created_at`, `expires_at`).
  - Default retention: **2 hours** and a global disk budget of **16 GiB** that the checkpoints of live sessions share, both configurable ([operations](../docs/operations.md#debugging-failed-builds)). The least recently used snapshots go first, on each write and every 30 seconds; one that a session can rewind to stays. A single snapshot can take the VM's 4 GiB of memory and more, so a budget of 4 GiB would keep none.
- **Job-scoped debug tokens (`ci_debug_tokens`):**
  - Token format: `shld_<32-byte-random-base64url>`, stored as SHA-256 hash in SQLite with `(token_hash, project_id, job_id, created_by_user_id, label, can_promote_scratch, expires_at, revoked_at, last_used_at)`.
  - Default TTL: **2 hours** (max 24 hours), revocable in one click from the job page.
  - Every request, and every ten seconds each command and terminal that goes on, checks the caller again; a token may do what the user who minted it still may. Whoever can't read all inputs of the commit (`ci_shelter_pins::may_see_ci_output`) can't debug it.
  - Auth guard `DebugCaller`: accepts either a normal signed-in user/API token with write/collaborator access to the project (or the owner of a scratch run), **or** a valid `shld_` token strictly matching the route's `(project_id, job_id)`. A `shld_` token is rejected on every other Shelter route.
- **Session lifecycle & quotas (`ci_debug_sessions` in memory + audit table):**
  - Per-user max concurrent live debug VMs: **2** (server-wide configurable cap, default **4**).
  - Idle timeout: **15 minutes** without API/TTY activity → auto-pause or terminate (keeping the base failure snapshot intact for re-attach).
  - Hard session lifetime: **2 hours**; per-exec default timeout **60 s** (max **600 s** for `rebuild`).
  - Security invariants:
    - Always `Network::None` (never inherits egress rules, private fetch tokens, or SSH CA agent).
    - Failed `effect` jobs never expose real secrets or SSH keys; a debug session for a failed effect only attaches dry-run values or `RecordingSinkServer`.
    - Every debug session start, exec count, file write, and promotion is recorded in a compact session audit row.

### 6.3 Unified Debug REST, SSE & WebSocket API

All routes live under `/api/v1/projects/{owner}/{project}/ci/jobs/{job_id}/...` (and work identically for scratch runs via their backing `sandbox_jobs.id`):

| Endpoint | Purpose |
| --- | --- |
| `GET .../failure-context` | **1-shot agent orientation** (no VM boot needed): returns failing `.drv`s, failing stdenv phases, diagnostic tail, `BuildGraph` failure nodes, preserved `/tmp/nix-build-*` paths, drv diff vs. base, and whether a fast snapshot is available. |
| `POST .../debug-tokens` | Mint a job-scoped `shld_` token (requires project member / scratch owner; never mintable by another `shld_` token). |
| `POST .../debug-sessions` | Restore failure snapshot (or cold-boot fallback) into a live `DebugVm`. Returns `{ session_id, mode: "snapshot" \| "cold_boot", failed_drvs, build_dirs, workspace: "/workspace", notice, expires_at }`. `notice` says it if there was a snapshot that couldn't be restored. One that never can be, as after an update, is deleted. A caller who asks again during a start gets the same session. |
| `GET .../debug-sessions` | The caller's live sessions, of all jobs, since they share one quota (a `shld_` token sees those of its job). The `409 debug_quota_user` of a start has them too, in `details.sessions`. |
| `POST .../debug-sessions/{sid}/exec` | Run `{ argv, cwd?, env?, drv_env?, stdin?, timeout_secs? }`. Returns `{ exit_code, stdout, stderr, duration_ms, truncated, timed_out }`; a command that ran out of time has no exit code but its output until then (or `Accept: text/event-stream` for live chunks). |
| `GET .../debug-sessions/{sid}/files?path=...` | Read a file from `/workspace`, `/source`, `/tmp/nix-build-*`, or `/nix/store/*` (UTF-8 or base64, size-capped). |
| `PUT .../debug-sessions/{sid}/files?path=...` | Write/create a file inside `/workspace` (rejects path traversal and writes outside `/workspace`). |
| `DELETE .../debug-sessions/{sid}/files?path=...` | Delete a file inside `/workspace`. |
| `GET .../debug-sessions/{sid}/list?path=...` | List directory entries (`name`, `kind`, `size`, `mode`): at most 5,000, with `truncated` if there are more. A session refuses a ninth request at once with `409 session_busy`. |
| `POST .../debug-sessions/{sid}/rebuild` | Run offline `nix build` (for specified drv/attr) or `nix flake check` against `/workspace` using the VM's warm `/nix/store`. Returns `{ passed, status, log, graph, failed_drvs, build_dirs }`; `build_dirs` has what failed builds left, the newest first. |
| `POST .../debug-sessions/{sid}/checkpoint` | Save a fast rewind point inside the session; returns `{ checkpoint_id }`. |
| `POST .../debug-sessions/{sid}/reset` | Rewind VM + `/workspace` to the initial failure state or a `checkpoint_id` (~30 ms). |
| `GET .../debug-sessions/{sid}/diff` | Unified diff of `/workspace` vs. `/source`, plus the changed files with their type and mode. New files that a `.gitignore` ignores and the `result` links of `nix build` are left out, and `.git` and `.jj` never appear. |
| `POST .../debug-sessions/{sid}/promote` | Commit `/workspace` changes via `server_commit::write` as a new **Scratch Run** (returns `{ scratch_run_id, commit_id, url, jj_bring_back_command }`). |
| `WS .../debug-sessions/{sid}/tty` | Interactive PTY (`stdin`/`stdout`/resize JSON frames) on the exact same VM for human debugging. |
| `DELETE .../debug-sessions/{sid}` | Terminate the debug VM immediately and release its slot. |

*(Keep all new `rest.rs` dispatch branches behind `Box::pin(...)` helpers to respect the debug stack-frame budget.)*

### 6.4 CLI (`shl ci debug`) & Built-in MCP Server (`shl mcp` + `/api/v1/mcp`)

Give agents **two zero-friction integration paths**—CLI for shell-tool agents and MCP for native MCP clients:

- **CLI (`crates/shelter-cli/src/ci.rs`):**
  - `shl ci inspect <job-id> [--json]` — prints the 1-shot failure brief without booting a VM.
  - `shl ci debug start <job-id> [--token shld_...] [--json]` — opens a debug session and prints `session_id`, build dirs, and failed drvs.
  - `shl ci debug exec <sid> [--drv <name>] [--cwd <dir>] [--json] -- <cmd...>` — structured execution with faithful exit code and clean stdout/stderr separation.
  - `shl ci debug read <sid> <path>` / `shl ci debug write <sid> <path> [--from-file <local>]` / `shl ci debug ls <sid> <path>`.
  - `shl ci debug rebuild <sid> [attr...]` — runs offline Nix verification inside the VM.
  - `shl ci debug checkpoint <sid>` / `shl ci debug reset <sid> [checkpoint-id]`.
  - `shl ci debug diff <sid>` — prints the unified diff.
  - `shl ci debug apply <sid>` — fetches the unified diff and applies it cleanly to the local `jj` working copy (or promotes to a scratch commit and runs `shl fetch && jj restore --from ...`).
  - `shl ci debug promote <sid>` — creates a Shelter scratch run from the VM's `/workspace`.
  - `shl ci debug shell <sid> [--drv <name>]` — connects a local interactive terminal over `WS .../tty`.
  - `shl ci debug stop <sid>`.
- **Built-in MCP server:**
  - **Local stdio MCP (`shl mcp`):** Thin stdio JSON-RPC MCP server inside `shelter-cli` using the user's configured Shelter credentials (or `SHELTER_DEBUG_TOKEN=shld_...`). Zero extra install—anyone with `shl` can point Claude Code, Cursor, Antigravity, or any MCP client at `shl mcp`.
  - **Hosted Streamable HTTP MCP (`/api/v1/mcp`):** Direct HTTP MCP endpoint on Shelter accepting either a user API token or a job-scoped `shld_` token, so cloud/remote agents can connect with just a URL and a single-job token.
  - **Tool set:** `get_failed_ci_context`, `open_debug_vm`, `debug_exec`, `debug_read_file`, `debug_write_file`, `debug_list_dir`, `debug_checkpoint`, `debug_reset`, `debug_rebuild`, `debug_diff`, `debug_promote_scratch`, `close_debug_vm` — plus read-only Nix context tools (`get_proposal_nix_impact`, `get_flake_outputs`, `scip_definition`, `scip_references`) so an agent diagnosing a failure can also inspect closure diffs and jump across pinned Shelter dependencies.

### 6.5 Browser UI: "Debug with Agent" & Browser Terminal

On any failed proposal check, trunk check, or scratch run in `src/components/ci/build-log.tsx` and `src/components/proposals/check-results.tsx`:
- **"Debug with Agent" popover:** Mints a 2-hour `shld_` token on click and offers 1-click copy tabs for:
  1. **Prompt snippet** (ready to paste into any coding agent with the job URL, `shld_` token, and `shl ci debug` / MCP instructions).
  2. **CLI command** (`SHELTER_DEBUG_TOKEN=shld_... shl ci debug start <job-id>`).
  3. **MCP config** (URL + Bearer `shld_` header).
  - Shows active tokens for this job with one-click **Revoke**.
- **"Open Debug VM" (Browser Workbench):** Opens a split view with a lazy-loaded Ghostty (`ghostty-web` / `libghostty-vt` WASM) terminal connected to `WS .../tty` on the left (with a dropdown to jump straight into a failed derivation's `drv_env`) and live **Changed Files / Diff / Run Offline Rebuild / Promote to Scratch Run** controls on the right.

---

## Phase 7: Deep Nix Review, Build Intelligence & Zero-Friction Onboarding

Upgrade Shelter's day-to-day Nix review and onboarding experience so slow evals, surprise rebuilds, and risky NixOS changes are obvious at a glance.

### 7.1 Per-Phase Build Logs, Critical-Path Waterfall & Eval Timing

- **Playpen (`playpen-nix/src/build_graph.rs`):**
  - Extend `BuildNode` with `phases: Vec<BuildPhase>` where each `BuildPhase` records `{ name, started_ms, elapsed_ms, log_lines, log_truncated }`, populated as `RES_SET_PHASE` events arrive. Keep top-level `log_lines` backward-compatible for nodes with no phases.
  - Record `eval_duration_ms` and guest `resource_usage` peak RSS on `Evaluation` (`playpen-nix/src/session.rs`) so Shelter can surface eval wall-clock time alongside GC allocations/thunks/function calls.
- **Shelter UI (`src/components/ci/build-log.tsx`, `src/components/proposals/nix-impact.tsx`):**
  - Inside each expanded `BuildNode`, render collapsible stdenv phases (`unpackPhase`, `configurePhase`, `buildPhase`, `checkPhase`, `installPhase`) with per-phase durations, **auto-expanding only the failing phase** and collapsing earlier passing phases.
  - Add a **Timeline** tab beside **Steps** and **Raw log** showing a horizontal critical-path waterfall of derivations (highlighting cache hits vs. slow local builds).
  - Add **Eval time** (`1.4 s → 4.1 s (+193%)`) to `EvalCostView` in `src/components/proposals/nix-impact.tsx` so accidental IFD or eager `nixpkgs` imports stand out in code review.

### 7.2 "Why Did This Rebuild?" Causal Diff

- Combine `DrvDiffView` (`src/components/ci/drv-diff.tsx`) with `BuildGraph` and `flake.lock` diffing:
  - For each rebuilt output on a proposal, compute the **shortest causal chain** from root cause (changed repo file or bumped `flake.lock` input) → changed `.drv` attribute (`src`, `env`, `builder`, direct input) → rebuilt output.
  - Collapse noisy transitive store-hash cascades by default, showing a clean 2–4 hop explanation ("Rebuilt because `Cargo.lock` changed → `vendor-cargo-deps.drv` → `shelter-server.drv`") with an expandable full drv diff underneath.

### 7.3 Semantic NixOS / System Diff & Fleet View

For flakes exporting `nixosConfigurations.<host>` or `deploy.nodes.<host>`:
- **Evaluation slice (`playpen/nix/scripts/lib/manifest.nix`):** Add an optional, `tryEval`-guarded lightweight `nixosSummary` per `nixosConfigurations` entry extracting structured, bounded metadata (never evaluating secret contents):
  - `systemdUnits`: unit names + content hashes of unit files
  - `firewall`: `allowedTCPPorts`, `allowedUDPPorts`, `enable`
  - `systemPackages`: package `pname` + `version` list
  - `etcFiles`: `/etc/...` target paths + store-path hashes
  - `kernelVersion` / `stateVersion`
- **Proposal Nix Impact card (`src/components/proposals/nix-impact.tsx`):** When a proposal changes a `nixosConfiguration`, display a crisp semantic diff before merge or deploy:
  - *"Host `prod-01`: restarts `nginx.service` · opens TCP `443` · modifies `/etc/ssh/sshd_config` · updates `caddy` `2.8.4 → 2.9.1` · closure `+14.2 MiB`"*
- **Fleet / Nodes view on the Flake page (`src/components/ci/flake-fleet.tsx`):**
  - Automatically rendered when `nixosConfigurations` or `deploy.nodes` exist.
  - Table of every host showing: architecture (`x86_64` / `aarch64`), last deployed commit vs. trunk ("2 commits behind"), closure size, CVE badge, pending semantic diff, SSH CA setup status (with a copyable 3-line NixOS snippet using `shelter.nixosModules.shelter-ssh-ca`), and one-click **Dry-activate (scratch)** or **Deploy** (for maintainers).

### 7.4 Zero-Friction Onboarding & Instant Binary Cache UX

- **Automatic `devShells` input caching on trunk:** Add a project setting (enabled by default for projects with binary caching on) to include `devShells.<system>.default`'s build inputs in trunk builds and publish them to the project binary cache, so contributors get instant `nix develop` on first clone.
- **`shl dev` and `shl run` (`crates/shelter-cli`):**
  - `shl dev [project-or-path] [-- <cmd...>]` and `shl run [project-or-path] [-- <args...>]` automatically inject Shelter's project binary cache (`extra-substituters` + `extra-trusted-public-keys`) and generate a temporary scoped `netrc-file` from the user's `shl` credentials (for private repos & private caches), then exec `nix develop` / `nix run`.
- **Enhanced `UseFlake` (`src/components/project-flake-use.tsx`):**
  - Offer both the zero-config `shl dev` / `shl run` one-liner and the standalone `nix develop --extra-substituters ... --extra-trusted-public-keys ...` snippet pre-filled with the project's cache URL and public key.
  - Show explicit cache readiness on `devShells` and `packages` in `FlakeOutputs` (`Cached · 38 MiB dl · x86_64, aarch64`).

---

## Phase 8: Ecosystem Graph, Automated Bisect, Live Eval & Supply-Chain Trust

Features that turn a Shelter instance into a cohesive multi-repo Nix ecosystem.

### 8.1 Cross-Repo Reverse-Dependency ("Used by") Graph & One-Click `follows` Proposals

- **One-click `follows` cleanup proposal:** Upgrade `FlakeInputsCard`'s existing duplicate-input detector (`src/components/project-flake-inputs.tsx`) with an **"Open `follows` cleanup proposal"** button that rewrites `flake.nix` / `.tack/pins.toml`, updates the lockfile via the existing lock-update worker, and opens a signed proposal showing the exact closure and eval-cost savings.
- **Reverse-dependency ("Used by") index (`shelter_input_dependents`):**
  - Whenever trunk's `flake.lock` is parsed on a project, index its Shelter-hosted input edges `(dependency_project_id, dependent_project_id, input_name, pinned_commit_id)` in SQLite.
  - Render a **"Dependents"** card on a project's Flake page showing visible downstream Shelter projects pinned to it, how many commits behind trunk they are, and a link to their pinned revision.
  - **Opt-in downstream dry-run checks:** Library maintainers can trigger (or configure on proposals) a scratch check of selected downstream Shelter projects with their `flake.lock` temporarily pointed at the proposal's commit—verifying zero downstream breakage before merging.

### 8.2 Smarter Scheduled Lock Updates

- Enrich automated proposals opened by `src/server/lock_update.rs` with a generated **Impact Summary** once checks finish: upgraded package versions (from closure diff), closure size delta, eval cost delta, and CVE delta (new vs. resolved CVEs).
- Add an opt-in project policy: **Auto-merge lock updates** when all checks pass, zero new CVEs are introduced, and no manual approval override is set.

### 8.3 Automated Nix Bisect (`shl ci bisect` + Flake History UI)

- **What users get:** On a broken trunk check, a new CVE, or a sudden closure-size / eval-cost jump in `src/components/ci/flake-history.tsx`, click **"Find offending commit"** (or run `shl ci bisect --good <rev> --bad <rev> --check <name> | --max-closure-delta <MiB> | --no-cve <id>`).
- **How it works:** A low-priority `bisect` workflow (`src/server/ci_bisect.rs`) walks the linear first-parent jj revset `good..bad`, evaluates/checks midpoints using existing cached results first and Playpen VMs for untested commits (bounded by max steps, e.g. 12), and reports the exact first bad commit + its `drv-diff` and `closure-diff` against its parent.

### 8.4 Sandboxed Live Flake Attribute Inspector

- Add an **"Inspect attribute"** bar on the Flake page (and `shl flake eval <attrpath> [-r REV]`) that evaluates a single flake attribute path (e.g., `nixosConfigurations.prod.config.services.nginx.virtualHosts`) inside a warm, strictly offline eval VM (`--eval-only`, bounded JSON output up to 256 KiB, 10 s timeout, no IFD/network).
- Cache results per `(commit_id, attrpath)` briefly so exploring nested NixOS options feels instant.
- It starts a VM, so it needs an account and `may_see_ci_output`, allows 30 evaluations per user in 10 minutes, and answers `429 eval_busy` instead of waiting for the CI slot. Without a local runner the recorded evaluation answers what it can (`nix_eval::lookup_in_manifest`).

### 8.5 Release SBOMs & Reproducibility Attestations

- **Exact Nix SBOMs:** Generate SPDX 2.3 and CycloneDX JSON SBOMs directly from `shelter_closure_snapshots` (exact store paths, versions, licenses, and derivation inputs—zero heuristic scanning) and attach them automatically to published Releases (`src/server/releases.rs`).
- **Signed reproducibility attestations:** When a Release's outputs have a passing `reproducible` entry in `shelter_reproducibility_results`, attach a server-signed provenance/reproducibility statement (signed with Shelter's existing `server_signing.rs` key) displayed as a verifiable badge on the Releases page.

---

## Dependencies

| Phase / Feature | Needs first | Size |
| --- | --- | --- |
| 5.1 Inline SCIP in `FileView` & Command Palette | Phases 1–4 (done) | Medium |
| 5.2 Dedicated `/scratch/[id]` workbench page | Phases 1–4 (done) | Medium |
| 5.3 Flake & Commit Deployments / Repro / CVE views | Phases 1–4 (done) | Medium |
| 5.4 Remote runner effect execution (`shelter-runner`) | Phases 1–4 (done) | Small |
| 6.1 Playpen `--keep-failed` + `DebugVm` snapshot/rewind | Nothing | Medium |
| 6.2–6.3 Shelter Debug Session manager, `shld_` tokens, REST/SSE/WS API | 6.1 | Large |
| 6.4 `shl ci debug` CLI + `shl mcp` + `/api/v1/mcp` | 6.2–6.3 | Medium |
| 6.5 Browser "Debug with Agent" popover & xterm workbench | 6.2–6.3 | Medium |
| 7.1 Per-phase `BuildGraph` + Waterfall + Eval duration | Nothing | Medium |
| 7.2 "Why did this rebuild?" causal diff | 7.1 (optional), existing `drv-diff` | Medium |
| 7.3 Semantic NixOS diff & Fleet view | 5.3 (for Deploy button) | Medium |
| 7.4 `devShells` caching + `shl dev` / `shl run` | Nothing | Small |
| 8.1 Reverse-dependency graph & one-click `follows` proposal | Nothing | Medium |
| 8.2 Smarter lock updates + opt-in auto-merge | Existing `lock_update.rs` & CVE diff | Small |
| 8.3 Automated Nix bisect | Existing `ci_automation.rs` | Medium |
| 8.4 Sandboxed live flake attribute inspector | Existing eval VM pool | Small |
| 8.5 Release SBOMs & reproducibility attestations | Existing closures, `ci_repro`, `server_signing` | Small |

## Open Decisions to Confirm Before Implementation

| # | Question | Recommendation |
| --- | --- | --- |
| 1 | Default failure snapshot policy | **Capture on failed `proposal`, `trunk` and `scratch` runs by default (x86_64)** with 2 h TTL and 16 GiB server disk cap, both configurable. |
| 2 | `shld_` token write scope | Allow **debug VM `/workspace` edits + creating a Scratch Run** (`can_promote_scratch = true` by default), never direct proposal pushes or merges—humans review/apply via `shl ci debug apply` or "Promote to Proposal". |
| 3 | MCP transport | Ship **both** `shl mcp` (local stdio for CLI agents) and `/api/v1/mcp` (Streamable HTTP for remote/cloud agents with `shld_` tokens), backed by the same tool definitions. |
| 4 | Browser terminal library | Use `ghostty-web` (`libghostty-vt` WASM) lazy-loaded only on the debug terminal drawer/workbench so normal Shelter pages pay zero bundle cost. |
| 5 | `devShells` caching default | Cache `devShells.<system>.default` inputs on trunk **on by default** when a project's binary cache is enabled, with a project toggle to opt out for oversized shells. |
| 6 | Auto-merge lock updates | **Off by default** per project; when enabled, requires all checks green + zero new CVEs + no unresolved evaluation errors. |
