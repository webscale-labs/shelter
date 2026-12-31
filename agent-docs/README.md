# Shelter Agent Documentation

This directory documents Shelter's SeaORM database architecture, entity relationships, and integration conventions with Treat.

## Index

- [database-schemas.md](database-schemas.md) — Architecture and inventory of all 40 SeaORM 2.0 entities (including `server_invites`, `signing_keys`, `server_signing_keys`, `releases`, and the proposal tables), composite primary keys, TypeID `DeriveValueType` newtypes, native `DeriveActiveEnum` enums, SQL foreign keys/unique constraints, `db::sync_schema` startup synchronization, and Treat-module discovery rules.
- [authentication.md](authentication.md) — `treat-auth` GitHub OAuth2 integration, server-backed sessions, `SHELTER_ADMIN_GITHUB_LOGINS` bootstrap, `server_invites` allowlist, GitHub profile/email sync, and `SignedIn`/`Admin`/`Visitor`/`ApiCaller` guards.
- [project-visibility.md](project-visibility.md) — Public, members, and private projects: the read check and every place that needs it and the setting (implemented), and the design of anonymous access and cached public pages.
- [project-reads.md](project-reads.md) — Project read APIs (refs, revisions, commits, files, diffs, conflicts, `flake.nix`, the Compare page's grouped changes): `jj-lib` on the server through a custom backend and per-project jj repo cache, the internal `Snapshot` API pinned to the current operation, its limits, Treat RPCs, and the JSON REST API under `/api/v1`, outside the protocol.
- [code-page.md](code-page.md) — The Code section (formerly Files and Commits): `/code` and `/code/{rev}/{path…}` with the Changes rail as the only revision control, the file sidebar's `Symbols | History` tabs, `/changes/{rev}`, and the empty and error states.
- [flake-page.md](flake-page.md) — The static `flakeInfo` read, offline Playpen evaluation, output diffs on default-bookmark pushes, and Flake page test cases.
- [file-icons.md](file-icons.md) — The Catppuccin icons of directory listings: how `FileIcon` picks one, `scripts/catppuccin-icons.mjs` and its pinned commit, the inlining safety rules, and the `--file-icon-*` tokens.
- [proposals.md](proposals.md) — Jujutsu-native Proposals: named and anonymous source refs, merge groups, CLI, schema, server merge pipeline, the project Proposals pages, and [sandbox checks](proposals.md#running-sandbox-checks).
- [embedded-subprojects.md](embedded-subprojects.md) — Repositories that belong to a parent project, starting with the wiki (implemented): paths (`owner/name+slug`), the lifecycle (create, move and delete with the parent), roles and merge rules, shared numbers and proposal list, release pins, and setting up, reading, editing and searching the wiki.
- [linked-proposals.md](linked-proposals.md) — Links between proposals of different projects: the merge gate of dependencies, the card on the proposal page, the CLI flags, and merging a proposal with its dependencies, and checking a set together.
- [combined-checks.md](combined-checks.md) — Pinning the proposed commit of a dependency in `flake.lock`, how Shelter recognises and updates such pins, what the sandbox runner must offer, and the experiment behind it, which also showed why a separate combined check doesn't work.
- [nix-forge-plan.md](nix-forge-plan.md) — Phased plan extending Shelter's Nix capabilities: Playpen proxy secret improvements, per-project secrets, SSH CA, more input sources, pinned dependent proposals, aarch64 checks, Hercules CI effects + `deploy-rs`, scratch runs, SCIP indices, per-proposal CVE reports, and reproducibility checks.
- [nix-forge-ux-plan.md](nix-forge-ux-plan.md) — Next-wave UX & agent-first debugging plan (Phases 5–8): surfacing SCIP/scratch/deployments/repro/CVEs in everyday pages, Playpen snapshot-backed failed-build debug sessions with structured REST/CLI/MCP access and job-scoped `shld_` tokens, per-phase build waterfalls, semantic NixOS diffs & Fleet view, `shl dev`, reverse-dependency graphs, automated bisect, live flake eval, and Release SBOMs.
- [nix-forge-phase9-plan.md](nix-forge-phase9-plan.md) — Phase 9 plan: hosted static sites for production and previews on a listener and domains of their own, private sites, custom domains, and what a reverse proxy has to do (9A); apps in microVMs (9B); four improvements for Nix projects (9C). The remote builder for macOS is on hold.
- [wiki-and-links-plan.md](wiki-and-links-plan.md) — The plan to build linked proposals, server commit signing, embedded subprojects, and the wiki: steps, order, the code each one changes, and the tests that finish it.
- [releases.md](releases.md) — Releases: drafts, publishing (resolve, tag check, source archive, server tag operation with a pin), the `releases` table and `shelter_archives`, RPCs and REST, the Releases pages, and what the design shows that needs CI (package builds, signed downloads, checks).
- [nix-cache.md](nix-cache.md) — The project-scoped signed Nix binary cache: `nix-cache-info`, `.narinfo`, and NAR reads under the REST path, the ed25519 key of each project, what a cleanup keeps, and how a passing trunk CI job exports and publishes its outputs and their runtime closure.
- [visual-checks.md](visual-checks.md) — The required way to look at signed-in pages: a debug build (`npm run build -- --profile dev`) on a copy of `shelter-data`, a local mock GitHub through `SHELTER_DEV_GITHUB_URL` (debug builds only), omp's managed Chromium on `localhost`, and cleanup.

## Tests

`cargo nextest run --workspace` runs all Rust tests, and `cargo nextest run -p shelter-server <part of a name>` some of the server's. `nix develop` has nextest. It gives every test a process of its own, so tests share nothing in memory.

- **VMs:** tests with real microVMs skip themselves unless `PLAYPEN_TEST_NIX_IMAGE` (a Playpen Nix image) and `PLAYPEN_VMM` (the `playpen-vmm` program) are set. Those of apps also need `SHELTER_TEST_APP`, the output of `nix build .#test-app`. Those of databases need `SHELTER_TEST_DATABASES`, from `nix build .#test-databases`; `SHELTER_TEST_KILLS` says how often one of them kills its databases (5). In a checkout with a `target`, never build with `path:`, as Nix then copies all of it into its store.
- **Setup:** `server()` in `src/tests/mod.rs` gives an empty server, and `ProjectFixture` in `src/tests/fixture.rs` a project with users, pushes and proposals. Each test has its own database, a copy of one with all tables.
- **Limits:** a test never waits for a real limit of the server. Set a lower one in `Limits`, or let the time pass with `pass` and `hurried` in `src/tests/mod.rs`.
- **Time:** a test must hold on a busy machine. Measure parsers with `shelter_testing::thread_time`, not with the clock.
- **Slow tests:** `RUSTC_BOOTSTRAP=1 target/debug/deps/shelter_server-<hash> -Zunstable-options --report-time` shows the time of each. One without a VM should stay below 2 s.

## Model of the CI job queue

`models/ci_jobs.qnt` states the rules of the job queue in [Quint](https://quint-lang.org): leases, attempts, effects, replaced pushes, runner rights, the audit log, and what a restart, a lost answer or a refused write may do. Its header lists the rules. Change one there and in [operations.md](../docs/operations.md) first, then in the server.

`src/server/ci_model.rs` replays `models/ci_jobs.traces.json` against the server in about a second and compares the rows of the queue after each step, without Quint. After a change of the model, `node scripts/ci-traces.mjs` writes new traces, for which it needs Quint 0.35 (`QUINT=<path>`); a test fails until then. The orders of events that broke a rule once have tests in `src/tests/ci_rules.rs`.

A `val` that ends in `Inv` must always hold, one that ends in `Wit` must be reached in some trace, and each `run` that ends in `Test` is one order of events. With Quint 0.35:

```sh
quint test models/ci_jobs.qnt
quint run models/ci_jobs.qnt --max-samples 200000 --max-steps 40 \
  --invariants $(grep -oE '\w+Inv\b' models/ci_jobs.qnt | sort -u) \
  --witnesses $(grep -oE '\w+Wit\b' models/ci_jobs.qnt | sort -u)
```

A new invariant needs a try with its rule broken in a copy of the model: if the simulation doesn't find that, it proves nothing.

## Hosted sites

[operations.md](../docs/operations.md#hosted-sites) is the guide for operators, and [nix-forge-phase9-plan.md](nix-forge-phase9-plan.md) has the design. In `src/server`:

| Module | Has |
| --- | --- |
| `sites.rs` | environments and deployments: what a job deploys, what is online, the settings |
| `site_previews.rs` | previews of proposals: whose commits go online by themselves, approvals, private inputs, limits |
| `site_domains.rs` | custom domains: which names are allowed, and the answer to a proxy |
| `site_listener.rs` | the second listener: which host gets which site, and each answer |
| `site_access.rs` | who may open a site, and the sign-in on its host |
| `site_apps.rs` | apps: when one starts and stops, places, pauses, logs, and the check of what a job sends. The virtual machine is `shelter_effects::app` |
| `site_files.rs`, `nar.rs` | the index of the files in a NAR, and the lookup of a path |

- **Hosts:** the site listener has no route or session of Shelter, and the main listener refuses all hosts below the hosting domains. Decide what a host is with `Domains::address` only.
- **Unknown and private look the same.** A host without a site must answer like one with a site that the caller may not open, also in time.
- **A session of a site works on one host.** The cookie is signed for the host that set it. A custom domain can go to another server, which then gets the cookies of its readers.
- **Apps:** one task has the virtual machine of an app and its place, from the start to the end. All others see only the state, whose lock nobody holds while a machine starts or stops. `src/tests/app_starts.rs` checks the rules with fake machines; `SHELTER_APP_ROUNDS=1000 cargo nextest run -p shelter-server random_visits` searches longer.
- **The log of an app** can hold what its visitors sent. Only `sites::app_log_of` gives it out, as it asks who may read it.
- **Proxies:** the examples in operations.md are for copying. After a change to one, run it: a private network namespace (`unshare -Urnm`) with a hosts file of its own lets the file run unchanged on port 443, with a local authority for the certificates.

## Database & Treat Sync Workflow

Shelter defines its database models directly with SeaORM 2.0 (`#[sea_orm::model]`) under `src/server/entities/*.rs` and synchronizes tables non-destructively at server startup via `crate::server::db::sync_schema`.

1. Edit SeaORM entities under `src/server/entities/`, TypeIDs in `src/server/typeid.rs`, enums in `src/server/enums.rs`, or Treat RPCs/DTOs in `src/server/`.
2. Run `node scripts/treat.mjs fmt` and `npm run check` (`treat gen` + `tsc --noEmit`) to regenerate TypeScript RPC bindings in `.treat/` and check types.
3. Run `cargo nextest run --workspace` to verify schema creation (`db::sync_schema`), SQLite foreign keys and unique constraints, composite primary keys, relation queries, and VCS project reconciliation.
