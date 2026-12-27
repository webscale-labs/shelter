# Shelter Nix Forge Plan

Date: 2026-12-26 · Status: Plan (decisions recorded below; checked against Shelter `main` at `651b80f` and Playpen `master` at `52719e8`).

Ten features, in four phases, take Shelter from a forge that builds Nix to one that also deploys, explains, and audits it.

## Where the code stands

- **Playpen's egress proxy is close, and needs targeted upgrades for secrets.** `EgressPolicy` (`crates/playpen/src/egress/policy.rs`) takes `CredentialRule { host, header, value }`, and the proxy terminates TLS with a per-runtime in-memory CA. Today, however:
  - `forward()` (`crates/playpen/src/egress/proxy.rs:326-329`) unconditionally strips and inserts `header` on every request to `host` — it does **not** match or swap a placeholder yet.
  - `EgressEvent` (`policy.rs:42-54`, `proxy.rs:112-115`) emits only `{ host, port, verdict }` once per `CONNECT` via lossy `try_send`, with no rule/secret identifier.
  - `allow_private` (`policy.rs:16`, `204-250`) is a sandbox-wide boolean; private/CGNAT/Tailscale/ULA destinations are blocked unless enabled for the whole sandbox.
  - `IDLE_TIMEOUT` (`proxy.rs:42`) is hardcoded to 300 s.
  - No `playpen-nix` VM uses `CredentialRule` yet.
- **Playpen already tunnels SSH.** A `CONNECT host:22` that matches an allow entry like `deploy.example.com:22` and has no credential rule becomes a raw tunnel (`proxy.rs:230-240`). The guest needs a CONNECT-capable `ProxyCommand` (`socat` or `nc -X connect`).
- **Shelter has no per-project secrets.** The only secrets are operator env vars and three server-wide key files (`auth.key`, `commit-signing.key`, `nix-cache.key`, loaded by `key_file.rs`). There is no SSH CA anywhere.
- **Remote runners (`ci_runners.rs`, `ci_runner_api.rs`):** Runners use `shlr_` enrollment tokens and `shlj_` per-lease tokens. Two current behaviors matter for effects:
  - `handle_poll` (`ci_runner_api.rs:331-370`) lets a runner send `PollRequest.labels` and overwrites `ci_runners.labels` in SQLite. Security-sensitive routing must **not** rely on runner-reported labels.
  - `MAX_LEASE_ATTEMPTS = 2` (`ci_runner_api.rs:53`) automatically requeues jobs after a 60 s silent lease, which is unsafe for non-idempotent effects.
- **Jobs and schema (`ci_automation.rs`):** `sandbox_jobs` (`ci_automation.rs:50-66`) has inline SQLite `CHECK` constraints on `kind IN ('trunk', 'proposal', 'eval')` and `status IN ('queued', 'running', 'passed', 'failed', 'timed_out', 'error')`. Adding new kinds or `superseded` requires a table-rebuild migration in `sync_schema`. `load_manifest` (`ci_automation.rs:914-920`) also orders by `kind DESC`, which relies on alphabetical order and must switch to explicit `kind` filtering. There is no CI scheduler (only `lock_update_schedules`), no per-branch serialization, and no cancelling of superseded jobs.
- **Proposal checks (`ci.rs`):** `run_isolated` (`ci.rs:1049`) calls `guest::check(&guest, &[], Some(updates))` without evaluating the manifest or building changed `packages`.
- **Pins:** `ci_lock_pins.rs` accepts only `type = github` from `flake.lock` and skips everything else silently. `crates/shelter-runner/src/pins.rs` holds a drifted, weaker copy (it skips reachability checks from `root`, silently drops `dir` and invalid pins, and has looser `valid_tarball_url` validation). Also, `playpen-nix/src/fetch.rs:52` allows `256` pins while `nix/scripts/fetch-sources.sh:17` caps at `128`, and `nix/nix-image.nix` does not install `gitMinimal`.
- **Multi-system gaps:** `ci_runners.rs` fans out jobs per system, but `ci_automation.rs` still hardcodes `BUILD_SYSTEM = "x86_64-linux"` in `is_built` (`L281`) and `run_flake` (`L1473-1480`).
- **No commit runs CI without a ref.** Packs with no ref expire after `UPLOAD_GRACE` (24 h, `storage.rs:103`). Anonymous proposals (`pr-N`) are the nearest thing to a hidden commit.

## Suggested order

1. **Foundations:** Playpen proxy secret upgrades (placeholder substitution, credential audit events, per-entry `allow_private`, configurable idle timeout), one shared pin module in `shelter-proto`, Shelter inputs as pinned trees (C2), per-project secrets, aarch64 checks for Playpen & Shelter.
2. **Inputs and pins:** other git and tarball hosts, private inputs, pins in place of combined checks, new-CVE reports.
3. **Effects:** the `herculesCI` output, an effects pool (with server-side runner trust and no auto-retry), the SSH CA with Playpen vsock agent port, the `deploy-rs` effect.
4. **Iteration and depth:** scratch runs with dry-run secrets, reproducibility checks, SCIP.

## 1. Playpen proxy upgrades and per-project secrets

Maintainers store secrets per project, write-only like GitHub, and most of them never enter a microVM. Effects (§6), private inputs (§3), and scratch runs (§7) all depend on this.

### Playpen egress proxy improvements

Before wiring secrets into VMs, upgrade `crates/playpen/src/egress/` so secrets behave cleanly and safely:

1. **Placeholder substitution on `CredentialRule`.** Allow a `CredentialRule` to specify a per-job opaque placeholder token (e.g. `shlsec_<random>`) alongside its real `Secret` value and allowed `HostPattern`s. In `forward()` (`proxy.rs`), when a request goes to a matching host, replace occurrences of the placeholder in request headers (supporting `Authorization: Bearer <placeholder>`, `token <placeholder>`, custom headers, and Basic-auth encodings as needed) rather than unconditionally overwriting a single header on every request. Keep whole-header injection available as an explicit mode when a tool doesn't accept a placeholder. This prevents credential leakage onto unauthenticated requests to the same host, allows multiple secrets on one host (e.g. two GitHub org PATs), and lets Hercules CI effects read placeholders out of `HERCULES_CI_SECRETS_JSON` cleanly.
2. **Reliable credential-use audit events.** Emit a structured credential-use event from `forward()` whenever a rule injects/substitutes a secret (carrying a host-assigned `rule_id` / `secret_id`, `host`, and `port`), plus per-rule hit counters and a dropped-event counter on `EgressHandle` so audit rows never silently miss secret uses when the channel is busy.
3. **Per-entry `allow_private`.** Move private-address permission off the sandbox-wide `EgressPolicy.allow_private` flag onto individual allowlist entries (or explicit admin-approved private target patterns/CIDRs). This lets projects deploy to Tailscale/WireGuard (`100.64/10`), RFC1918, or ULA hosts and fetch from self-hosted Git instances without opening SSRF to the host's LAN for every allowed host.
4. **Configurable idle timeout.** Allow `EgressPolicy` to override the hardcoded 300 s `IDLE_TIMEOUT` (`proxy.rs:42`) for long-running SSH and effect tunnels.

### Per-project secrets in Shelter

**What users get:** a Secrets page under project settings. Each secret has a name, a kind, the hosts it may be used for, and where it is available. Values can be replaced but never read back.

**Kinds, by how far they stay from the VM:**

| Kind | Where the value lives | How the job uses it |
| --- | --- | --- |
| HTTP header / token | Host memory only | A Playpen `CredentialRule` with placeholder substitution for its allowed hosts. The guest only sees a per-job placeholder. |
| SSH deploy | Never stored. Shelter's CA signs a short-lived cert (§2). | A forwarded SSH agent on the host over a dedicated vsock port. |
| SSH key (fallback) | Host memory only | Loaded into the same host-side agent, for targets that can't trust a CA. |
| File | Inside the VM | Written into the effect's secrets file. Marked "enters the VM" on the Secrets page and effect results. |

The File kind exists because some tools sign requests with the secret itself (AWS SigV4, GPG), so no proxy substitution can stand in for it.

**Availability:** default is trunk effects only. A secret can also be offered to scheduled jobs. Proposal checks never get secrets, because the author can already run any code there. A source-fetch credential stays on the host, and serves a commit off trunk only for pins that trunk's lock has identically, that are other commits of a repository of trunk's lock in a commit of the lock updater, or that a maintainer allowed for that one commit by starting its check (`ci_shelter_pins::job_inputs`, `approve_inputs`). Scratch runs get the secret's dry-run value (§7).

**How it fits the code:**

- A fourth key file, `secrets.key`, through `key_file.rs`. Values are encrypted with XChaCha20-Poly1305 and the project ID as associated data.
- A `project_secrets` SeaORM entity: project, name, kind, allowed hosts, availability, ciphertext, dry-run value, version/updated timestamp (used for private bundle cache invalidation), created and last used.
- Settings and REST beside `settings.rs`. Audit rows when a job uses a secret, built from Playpen's credential-use audit events (for HTTP secrets) and the host-side SSH agent's sign log (for SSH secrets).
- **Remote runner trust (server-controlled, never via runner-reported labels):** Add a server-side `trusted_for_effects` boolean column on `ci_runners` (editable only by admins for instance-wide runners; project-scoped runners controlled by project maintainers). In `ci_runner_api.rs`, gate `effect` jobs on `trusted_for_effects` directly in `try_claim_job`, and stop `handle_poll` from overwriting server-assigned labels with `PollRequest.labels`. The lease response for an effect carries the secret rules the job needs, held in runner memory for the lease only.

**Not in Playpen yet:** credentials in `playpen-nix`'s fetch VMs. `fetch.rs` currently says they never receive any, and `docs/NIX_CI.md`'s Trust section will be updated alongside §3.

## 2. Shelter as an SSH certificate authority

Shelter signs a per-job SSH user certificate that lives for the job, held in an agent on the host, so no deploy key enters the VM or Shelter's database. Nothing like this exists today: runners authenticate with `shlr_` and `shlj_` bearer tokens (`ci_runners.rs`, `ci_runner_api.rs`).

**What users get:** a project's deploy targets trust the project's CA public key (`TrustedUserCAKeys`) and list the principals of each user (`AuthorizedPrincipalsFile`). The NixOS module `shelter-ssh-ca` of Shelter's flake writes both, and the deploy settings show the configuration for it. No private key is ever pasted into Shelter.

**How a job gets a cert:**

1. The host that runs the effect (the server, or a trusted remote runner) generates an ephemeral ed25519 keypair in memory and starts a host-side SSH agent holding it.
2. It submits the ephemeral public key to Shelter authenticated with the job's `shlj_` lease token. Shelter verifies the lease belongs to an active `effect` job for that project, caps signing to **at most one cert per lease attempt**, and signs a user cert: principals from the project's deploy settings, `valid_before` bound to the job's remaining effect timeout plus a small margin, a `key_id` naming project, job, and commit, and `force-command` left off so `deploy-rs` can run.
3. The agent reaches the guest over a **dedicated fourth vsock port in Playpen**, enabled only in effects runtimes (a new field in `VmmConfig`, `crates/playpen-proto/src/vmm.rs`). Snapshot compatibility changes only for effects runtimes, which don't use snapshots. This avoids guest `socat` and keeps agent traffic completely separate from HTTP egress.
4. The host-side SSH agent logs each sign operation (key ID, target/timestamp) into the job's secret audit log. The key and agent die with the lease.

SSH to the target itself goes through the egress proxy as a raw `CONNECT host:22` tunnel to an allowed target (using per-entry `allow_private` when the target is on Tailscale/WireGuard/LAN). Host keys come from a non-secret `known_hosts` list in the project's deploy settings.

**Keys:** one CA key per project, so a leaked key affects only one project. Store encrypted CA keys in a SeaORM table (`project_ssh_ca_keys`: `project_id`, `fingerprint`, `public_key`, `ciphertext` encrypted with `secrets.key` using `project_id` as AAD, `created_at`, `retired_at`, `revoked_at`) rather than flat files beside `commit-signing.key`. Rotation and revocation follow `server_signing.rs`.

The same CA could later issue runner certs in place of `shlr_` tokens. That is optional and not planned here.

## 3. More input sources

Flakes with inputs from this Shelter, other git or tarball hosts, and private repositories evaluate and check like GitHub inputs do. Today `ci_lock_pins.rs` accepts only `type = github` from `flake.lock` and skips the rest, and the check then fails inside Nix.

**Steps, in order:**

1. **One pin module in `shelter-proto`.** Replace both `src/server/ci_lock_pins.rs` and `crates/shelter-runner/src/pins.rs` with one shared pin extractor in `shelter-proto` (fixing the runner copy's drift on reachability, `dir`, invalid pins, and `valid_tarball_url`). Also align the pin-count cap between `playpen-nix/src/fetch.rs` (256) and `nix/scripts/fetch-sources.sh` (128).
2. **Shelter-hosted inputs (C2 of [combined-checks.md](combined-checks.md)).** A `type = git` input whose URL is this server's origin plus `/{owner}/{name}` is exported from storage as a pinned tree and checked against `narHash` in the guest. No network and no token. This covers checks, trunk builds, baselines, and evaluations. Remote runners fetch the trees on their lease token, so `ClaimedJob` gets a list of tree URLs + hashes. Refuse `submodules`, `lfs`, `exportIgnore`, and unknown attributes.
3. **Other public hosts.** `git` inputs over HTTPS, and the `gitlab` and `sourcehut` lock types, which Nix fetches as tarballs. Add new pin types beside `GithubPin` and `TarballPin` in `playpen-nix/src/fetch.rs`, `check_pins`, and `nix/scripts/fetch-sources.sh`. Add `gitMinimal` to Playpen's `nix/nix-image.nix` (so `builtins.fetchTree { type = "git"; ... }` can execute `git`) and ensure `GIT_SSL_CAINFO` / `SSL_CERT_FILE` point at `/etc/ssl/certs/ca-bundle.crt`. The fetch VM's allowlist becomes the global list plus hosts a project adds in settings (with admin-approved per-entry `allow_private` for self-hosted Git instances).
4. **Private inputs.** The fetch VM's `EgressPolicy` gets the project's HTTP-header/token secrets for those hosts as `CredentialRule`s (using placeholder substitution or host-scoped injection so credentials stay in host memory and never leak to unauthenticated requests). Bundles fetched with a credential must never enter the shared bundle cache (`fetch.rs:348-367`): either key them by `(project_id, pins, credential_version_hash)` and evict on secret edit/delete, or skip caching credentialed bundles.
5. **Lock updates for Shelter inputs.** `lock_update.rs` updates only `github` inputs in `flake.lock` (around line 1469) and Shelter projects only in the Tack lock. Extend it to `git+https` inputs of this server, computing `narHash` and `revCount` off the hot request path (with bounded/cached `revCount` on long histories). §4 builds on this.

**Private Shelter projects** are implemented (`public`, `members`, `private`, one rule in `access.rs`). The rule from [combined-checks.md](combined-checks.md) still applies: a private project's tree is only exported into checks of projects its maintainers allow.

## 4. Pinned dependent proposals, in place of combined checks

A dependent proposal pins the dependency's proposed commit in its own `flake.lock`, and its normal check passes once Shelter inputs work (§3 step 2). No second kind of result, no extra table, nothing near the merge gate. [combined-checks.md](combined-checks.md), [linked-proposals.md](linked-proposals.md), and [README.md](README.md) are updated to this design.

**Example:** `web#12` needs `api#41`. Its author runs `nix flake update api` against `git+https://shelter.example/nea/api.git?rev=<head of api#41>`, as they must to work locally anyway. Shelter's git endpoint already serves a commit no bookmark names (observed in the experiment).

**What Shelter adds:**

- **Recognise the pin.** When reading a lock file, map each Shelter input's `rev` to a proposal revision of that project. Because `proposal_review_commits` only records reviewed commits and `proposal_revisions` stores only `(head_commit_id, base_commit_id)` without `change_id`, resolve `rev` via `proposal_revisions` + a proposal commit/change-ID lookup (backed by jj storage for non-head stack commits) together with `proposal_merge_groups.merged_change_ids` and `merged_head_commit_id`. The Nix impact card and the Linked proposals card say "Pins nea/api#41 (unmerged)".
- **Warn, don't block.** A pinned commit that is in no bookmark or tag gets a warning on the proposal and in the merge plan, because it can disappear when the dependency is rebased or pruned. Pruning keeps proposal history pinned (`prune.rs`), so the commit stays readable while the proposal exists.
- **Notice a stale pin.** A push to `api#41` makes `web#12`'s pin an older version of it. Shelter says so and offers **Update pin** (never automatic on push).
- **Bump by change ID on merge, automatically.** Match the pinned commit's jj `change_id` against `proposal_merge_groups.merged_change_ids` to find the landed commit (`merged_head_commit_id`), which works for both **rebase** and **squash** merges. Shelter writes a server-signed bump commit onto `web#12` through `proposals/file_edit.rs`, using §3 step 5 for the new lock entry. A project setting, **Pin updates: manual only**, turns this into an **Update pin** button instead. The proposal's own check then covers the commit, and the merge group needs a new approval if the project requires approvals.
- **REST:** `GET proposals/{n}/pins` and `POST proposals/{n}/pins/update` with `{ "input": "api" }` in the JSON body (avoiding URL path breakage on nested inputs like `"api/core"`).
- **Merge with dependencies** stops after the dependency merges and before the dependent, with the reason `pin_update_needed`.

## 5. aarch64-linux flake checks

Playpen builds for `aarch64-linux` but only checks `x86_64-linux`. A small, independent change.

- **Playpen:** `flake.nix:10` builds packages and dev shells for both systems, and guest scripts take `@system@` since `57bdf78`. `checks` exists only as `checks.x86_64-linux` (`flake.nix:50`, `nix/checks.nix`: format, clippy, test). Add `checks.aarch64-linux` with the same three. VM tests already skip without images.
- **Snapshots stay x86_64 only** (`crates/playpen/src/cpu.rs:33-35`), so aarch64 sessions cold-boot. That is slower but correct.
- **Docs:** `docs/NIX_CI.md` lines 234 and 243 still say the Nix layer is x86_64 only.
- **Shelter:** per-system fan-out exists (`job_key` gets a `:system` suffix, `ci_runners.rs:409`), **but** `ci_automation.rs` still hardcodes `BUILD_SYSTEM = "x86_64-linux"` in `is_built` (`L281`) and `run_flake` (`L1473-1480`). Generalize those to the job's `target_system` so multi-system `packages_to_build` and `proposal_nix_impact` handle `aarch64-linux` properly. The in-process runner only takes x86_64 jobs, so aarch64 needs a remote `shelter-runner`. End-to-end VM runs should include one aarch64 host.

## 6. Hercules CI effects, and a deploy-rs effect

Flakes that already use `hercules-ci-effects` run their effects on Shelter unchanged, after trunk builds pass, one at a time per bookmark. Needs §1 and §2.

**Implemented** in `crates/shelter-effects`, `ci_effects.rs` and `ci_schedules.rs`; [flake-page.md](flake-page.md#effects-and-fleet) has the parts, and [operations.md](../docs/operations.md#effects-and-deployments) the behavior.

**The format to match** (from the Hercules docs and `effects/effect/effects-setup-hook.sh`):

- `herculesCI` is a flake output, a function or an attribute set. Its arguments include `ref`, `branch`, `tag`, `rev`, `shortRev`, and `primaryRepo` (`outPath`, `owner`, `name`, `webUrl`, `remoteHttpUrl`, `forgeType`, ...).
- Jobs are `onPush.<name>.outputs` and `onSchedule.<name>` with `.when` (`minute`, `hour`, `dayOfWeek`, `dayOfMonth`, UTC). Without `onPush`, a `default` job builds `packages`, `checks`, `devShells`, `apps`, `nixosConfigurations`, and `effects`. `ciSystems` limits systems.
- An effect is a derivation with `isEffect = true` under `outputs.effects`. It is not built: its builder runs in a sandbox with network.
- **Secrets:** `HERCULES_CI_SECRETS_JSON` names a JSON file. `readSecretString name .path` reads `.[name].data | .path` from it. `mkEffect`'s `secretsMap` maps local names to agent secret names.
- **State:** `getStateFile` and `putStateFile` call `$HERCULES_CI_API_BASE_URL/api/v1/current-task/state/<name>/data` with a bearer token read from the `hercules-ci` secret.
- Other env: `IN_HERCULES_CI_EFFECT=true`, `HERCULES_CI_PROJECT_ID`, `HERCULES_CI_PROJECT_PATH`.

**How Shelter runs one:**

1. **Schema migration.** Rebuild `sandbox_jobs` in `sync_schema` to widen its SQLite `CHECK` constraints (`kind` adds `effect`, `scratch`, `reproducibility`; `status` adds `superseded`), and update `load_manifest` (`ci_automation.rs:914-920`) to filter `kind` explicitly rather than ordering by `kind DESC`.
2. **Evaluate and stage inputs.** Extend `playpen-nix`'s `nix/scripts/lib/manifest.nix` with a `herculesCI` kind: call it with Shelter's values, list jobs, mark effects. The trunk job builds each effect's `inputDrvs` (like `buildDependenciesOnly`, *not* the effect derivation itself) and stores the effect's closure in an internal/private effect-closure store (separate from the public project Nix binary cache, so NixOS configs and deploy scripts aren't unexpectedly exposed on public projects).
3. **Queue.** An `effect` kind in `sandbox_jobs`, keyed by op seq and bookmark, eligible only for the server's own effects pool, project-scoped runners, and instance runners with server-controlled `trusted_for_effects = true` (§1). A job starts only when the previous effect on that bookmark has ended. When a newer push lands, older queued effects on that bookmark are marked `superseded`, unless the effect opts out (e.g. a release publisher). **Never auto-retry effects on lease timeout:** set `max_attempts = 1` so the lease reaper marks lost leases as `error` (manual retry) instead of double-deploying. Effects run only for deploy bookmarks (trunk by default; maintainers may add others with audit logging).
4. **Run.** A Playpen `Sandbox` in a separate pool (using a thin effects image or a host-staged read-only `/nix/store` mount populated from the effect's closure — not a `NixSession`). `Network::Proxy` with: the project's deploy hosts in `allow` (with per-entry `allow_private` where approved), its HTTP-header/token secrets as placeholder-substituting `CredentialRule`s, a `Route` for `shelter.internal` to the state API, configurable `IDLE_TIMEOUT`, and Playpen's dedicated SSH-agent vsock port. The builder runs with the derivation's environment, wrapped in a timeout from the effect or the project.
5. **Secrets file.** Shelter writes `HERCULES_CI_SECRETS_JSON`. HTTP secrets (including `hercules-ci`) appear as per-job placeholders that Playpen's proxy substitutes only on requests to their allowed hosts (`shelter.internal` for `hercules-ci`). File-kind secrets are written as real values, with warnings on the Secrets page and result page.
6. **State files** are stored per project and name in the data directory (`effect-state/`), served by the state endpoint.
7. **Results** show on the commit and the bookmark: log, exit, duration, and which secrets and hosts it used (from Playpen's credential-use audit events and the host SSH agent's sign log).

**Not at first:** `GitToken` secrets (Shelter refuses `git-receive-pack` anyway), `__hci_effect_mounts`, `extraInputs`.

**The `deploy-rs` effect.** Shelter's flake exports `lib.effects.deployRs { deploy, node, profile ? "system" }` (`nix/deploy-rs-effect.nix`), where `node` is the name in `deploy.nodes`. The profile path is in the effect's closure and nothing is evaluated during the deploy. At run time:

- SSH goes through the proxy tunnel to the node's `host:22`, with the vsock-forwarded SSH agent and the job's CA cert.
- The effect writes an SSH config with `ProxyCommand`, `UserKnownHostsFile`, `StrictHostKeyChecking=yes`, `ServerAliveInterval 30`, and `ServerAliveCountMax 3` (preventing proxy idle timeouts during activation/rollback waits), and passes `-F <ssh_config>` via both `~/.ssh/config` and `NIX_SSHOPTS` so `nix-copy-closure` / `nix copy` uses the same tunnel.
- The target substitutes from the project's Nix cache if it can reach it, otherwise the effect copies the closure over SSH.
- `deploy-rs`'s magic rollback needs the effect's timeout to exceed activation plus confirm time (defaults 240 s and 30 s; verify during implementation). The effect sets its timeout from the node's settings.
- The effect does not use the `deploy` binary, which evaluates the flake. It calls the `activate-rs` of the profile, and confirms by deleting its canary file, as `deploy` does.

## 7. Testing CI and effects without throwaway commits

Like sourcehut's build editor: users run checks and effects on their working copy, from the CLI or the browser, and nothing appears in the project's history. Checks alone need nothing else; effects need §1 and §6.

**From the CLI:** `shl ci run [-r REV] [--effects]` uploads the jj working copy commit (default `@`) and starts a scratch run. Output streams like a proposal check, and the command prints a link to the run's page.

**In the browser:** a scratch run's page has an editor for `flake.nix` (and other files). **Run again** saves the edit as a new scratch commit on top and runs it. A button copies the `jj` command that brings the edited files back to the user's working copy.

**How it fits the code:**

- **Hidden commits.** Packs with no ref expire after 24 h (`storage.rs:103`). A scratch run adds a server-owned ref, like the anonymous proposals' `pr-N` refs (`proposals/service.rs`): not advertised, excluded from `git-upload-pack` and `shelter_clones`, excluded from permanent `prune.rs` pins, owned by the user, capped per user/project (count and bytes), and deleted after 7 days or when a newer run of the same change replaces it.
- **Jobs.** A `scratch` kind in `sandbox_jobs`, below trunk and proposal jobs and above page-visit evaluations. At most one queued per user and change.
- **Browser edits** reuse `proposals/file_edit.rs`, with a scratch ref as a new target beside bookmark, anonymous proposal, and open proposal.
- **Effects in a scratch run get dry-run secrets:**
  - When a secret has a configured dry-run value, Playpen's `CredentialRule` substitutes that dry-run value on requests to its allowed hosts.
  - When a secret has **no** dry-run value configured, Shelter denies egress to its hosts (or routes them to the recording 200 sink) by default rather than sending a bogus generated token to a real external API.
  - Hosts can also be pointed at a recording `Route` that answers 200 and logs the request, for a run that touches nothing.
  - SSH effects open no SSH connection in a scratch run by default (enabling `--dry-activate` requires an explicit project setting with its own CA principal).

**Fork a failed VM (later).** Playpen can already `Sandbox::fork` a running VM, with its processes, in about 30 ms. `NixSession` keeps its VM alive after `check` until `close`, so a failed scratch check could hand the user a shell in a fork. `playpen-nix` exposes no API for it yet, snapshots are x86_64 only, and the shell would need a terminal on the page. Worth its own design.

## 8. SCIP indices with cross-project links

Go to definition and find references on the Code page, across files and across Shelter projects that a flake pins. Today `symbols.rs` gives a per-file outline from tree-sitter (17 grammars), computed on read and stored nowhere. That stays as the fallback, including for Nix, which has no known SCIP indexer.

**Two sources of an index:**

- **A flake output.** A project exposes `scip.<system>.<name>`, derivations whose output is `index.scip`. Extend `nix/scripts/lib/manifest.nix` to enumerate `scip` (keeping the 1024-output cap in mind) and build them in the trunk job offline with the project's own toolchain (trunk-only at first so proposal checks don't pay the build cost). This is the reliable path, because indexers like `rust-analyzer scip` and `scip-typescript` need the project's dependencies, which the flake already pins.
- **Shelter-run indexers.** For projects without the output: Shelter picks an indexer by language and runs it in a VM with the project's `devShells.default`. Offline it works only when dependencies are vendored by the flake. Start with Rust (via crane-style vendored deps) and TypeScript, and say on the page when an index couldn't be made.

**Storage and reading:**

- A new `index` step after trunk builds, trunk only at first. Parse `index.scip` with the `scip` crate and write compact per-commit/per-file indexed lookup blobs to S3/assets (cached on disk on read) instead of inserting hundreds of thousands of per-occurrence rows into SQLite. Keep only commit-level index metadata and the cross-project package/symbol mapping in SQLite. Old commits keep the index of the nearest indexed ancestor, shown as such.
- The Code page asks `reads.rs` for occurrences at a position. Ranges are highlighted, clicks go to the definition.

**Cross-project links:** SCIP symbols name their package (manager, name, version). For a Shelter input in `flake.lock`, Shelter knows the exact commit (§3), so a symbol from a package that maps to that project links to its index at the pinned commit. The mapping from package name to Shelter project comes from the dependency's own index metadata, with a project setting to override it.

## 9. New-CVE report per proposal

The Nix impact card lists CVEs that a proposal adds to an output's runtime closure, and nothing that was already there. Trunk gets the full list on its own page.

**What exists:** trunk builds store each output's whole runtime closure as dix-v1 JSON in `shelter_closure_snapshots` (`nix_diff.rs`, `storage.rs:199`). `ProposalNixImpact` already diffs closures per changed output (`ci_automation.rs:828-870`).

**Gap:** proposal checks (`ci.rs:1049`) currently pass `&[]` as `packages` and skip evaluation and `record_published`. Capturing closures and scanning changed outputs on proposals requires proposal checks to evaluate the manifest (or reuse the eval manifest), build changed `packages`, and call `NixSession::snapshots` without publishing to the binary cache. Note the added proposal-check runtime/cost and make sure timeouts and limits account for it.

**How it runs:**

- **Vulnerability database spike first:** NVD retired legacy JSON 1.1 feeds in Dec 2023, so upstream `vulnix` needs either NVD API v2 (with key/rate-limiting), a maintained community mirror/fork, or an alternative feed (e.g. OSV / `nix-vulns`). Verify the exact scanner + feed refresh mechanism before baking the scanner into `image-nix`.
- As built, the server scans the recorded closure snapshots itself, when a report is read ([flake-page.md](flake-page.md#cve-reports)). A scan in the check VM would only know the advisories of the day of the build, and would trust the project's VM for the result.
- The server downloads the feeds itself, daily, into one shared database. They are operator-chosen URLs whose JSON is parsed in memory-safe code with size limits, and a fetch VM would leave that parsing on the host anyway, and need CI to be set up.
- **The report** is head minus base, per output: "Adds CVE-2026-1234 (openssl 3.4.1)". Whitelists use a TOML file in the repo (compatible with `vulnix`'s format), so the same file works locally.

## 10. Reproducibility checks

A project can opt in to rebuilding trunk outputs on a schedule it sets, and Shelter shows which outputs rebuild bit for bit. Off by default, trunk only.

**What users get:** a setting with the outputs to check (default: `packages`) and a schedule. A Reproducibility page lists each output's last result: same, differs, or failed to rebuild, with the date and commit.

**How it fits the code:**

- **Scheduler.** CI has none today. Reuse the pattern of `lock_update_schedules` (`lock_update.rs:192-213`) as a general CI schedule table. `onSchedule` jobs from §6 use the same table, so build it once, with cron-like fields that match Hercules' `when`.
- **Playpen.** `NixSession::rebuild(drv, limit, max_nar_bytes)` rebuilds one derivation offline: it imports the original from the project's cache, or builds it first, stages everything needed to build the derivation again (a supplied output would hide that its inputs are missing), builds it a second time, and compares the NAR hash of every output. NARs of outputs that differ are read out with `rebuild_nar`.
- **Jobs.** A `reproducibility` kind in `sandbox_jobs`, lowest priority, one per project at a time. It rebuilds each checked derivation from scratch, so it costs about as much as a cold trunk build of those outputs.
- **On a difference,** keep both NARs (original and rebuilt) for a week, and show which files differ. Running `diffoscope` is a later step: it is heavy and needs its own image.

Proposals are left out, as decided on 2026-12-26.

## 11. Dependencies

| Feature | Needs first | Size |
| --- | --- | --- |
| 1a. Playpen egress proxy upgrades (placeholders, audit events, per-entry `allow_private`, idle timeout) | Nothing | Medium |
| 1b. Per-project secrets & server-side runner trust | 1a | Medium |
| 2. SSH CA & Playpen vsock SSH-agent port | 1a, 1b | Medium |
| 3. Input sources, steps 1–2 (shared `shelter-proto` pin module, Shelter inputs) | Nothing | Medium |
| 3. Input sources, steps 3–5 (other hosts + `gitMinimal`, private inputs, lock updates) | 3.1–3.2; step 4 also needs 1a–1b | Medium |
| 4. Pins in place of combined checks | 3.2, 3.5 | Small |
| 5. aarch64 checks (Playpen + Shelter `BUILD_SYSTEM` cleanup) | Nothing | Small |
| 6. Effects and `deploy-rs` | 1a, 1b, 2; `sandbox_jobs` migration; effects runner pool | Large |
| 7. Scratch runs | `sandbox_jobs` migration; 1a, 1b, and 6 for effects | Medium |
| 8. SCIP | Nothing; 3.2 for cross-project links | Large |
| 9. New-CVE report | Proposal package builds & closures (part of 9); feed spike | Medium |
| 10. Reproducibility | CI schedule table (shared with `onSchedule` in 6); `sandbox_jobs` migration | Medium |

Sizes are rough guesses from the amount of code each touches, not estimates of time.

## 12. Decisions

All decided on 2026-12-26:

| # | Question | Decision, and why |
| --- | --- | --- |
| 1 | Playpen secret injection model | **Improve Playpen's proxy** with placeholder substitution, reliable credential-use audit events, per-entry `allow_private`, and configurable `IDLE_TIMEOUT`. Solves multi-secret hosts, `HERCULES_CI_SECRETS_JSON`, Tailscale/LAN deploys, and accurate auditing cleanly. |
| 2 | Which runners may run effects? | **Server's own effects pool, project-scoped runners, and admin-trusted instance runners**, enforced via a server-controlled `trusted_for_effects` column on `ci_runners` (never runner-reported labels), with `max_attempts = 1` (no auto-retry). |
| 3 | Superseded effects on a bookmark | **Skip older queued ones** when a newer push lands (marked `superseded`), with a per-effect opt-out. |
| 4 | Deploy bookmarks | **Trunk by default.** Maintainers may add others, such as `staging`, and each change is logged. Merge rules decide who may push there. |
| 5 | File-kind secrets | **Allowed**, with a warning on the Secrets page and the effect's result that the value enters the VM. |
| 6 | SSH agent path | **A dedicated fourth vsock port in Playpen**, only in effects runtimes. Needs no guest `socat` or proxy hostname, and keeps agent traffic separate from egress. |
| 7 | Dry-run SSH and missing dry-run secrets | **No SSH in scratch runs by default** (`--dry-activate` is an explicit project setting with its own CA principal). HTTP secrets without a configured dry-run value deny egress to their hosts (or use the recording 200 sink) instead of sending bogus tokens to real APIs. |
| 8 | SCIP output name | **`scip.<system>.<name>`.** Keeps indices out of `packages` and the binary cache. `nix flake check` only warns about an unknown output. |
| 9 | Pin bumps | **Automatic on merge**, with a project toggle for manual only; push to a dependency only offers **Update pin**. Uses `POST proposals/{n}/pins/update` with `{ "input": "…" }` in the body. |
| 10 | Rewrite `combined-checks.md` | **Done** in [combined-checks.md](combined-checks.md), [linked-proposals.md](linked-proposals.md), and [README.md](README.md). |
