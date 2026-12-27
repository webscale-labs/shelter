# Shelter Agent Documentation

This directory documents Shelter's SeaORM database architecture, entity relationships, and integration conventions with Treat.

## Index

- [database-schemas.md](database-schemas.md) — Architecture and inventory of all 32 SeaORM 2.0 entities (including `server_invites`, `signing_keys`, `server_signing_keys`, `releases`, and the proposal tables), composite primary keys, TypeID `DeriveValueType` newtypes, native `DeriveActiveEnum` enums, SQL foreign keys/unique constraints, `db::sync_schema` startup synchronization, and Treat-module discovery rules.
- [authentication.md](authentication.md) — `treat-auth` GitHub OAuth2 integration, server-backed sessions, `SHELTER_ADMIN_GITHUB_LOGINS` bootstrap, `server_invites` allowlist, GitHub profile/email sync, and `SignedIn`/`Admin`/`Visitor`/`ApiCaller` guards.
- [project-visibility.md](project-visibility.md) — Public, members, and private projects: the read check and every place that needs it and the setting (implemented), and the design of anonymous access and cached public pages.
- [project-reads.md](project-reads.md) — Project read APIs (refs, revisions, commits, files, diffs, conflicts, `flake.nix`, the Compare page's grouped changes): `jj-lib` on the server through a custom backend and per-project jj repo cache, the internal `Snapshot` API pinned to the current operation, its limits, Treat RPCs, and the JSON REST API under `/api/v1`, outside the protocol.
- [code-page.md](code-page.md) — The Code section (formerly Files and Commits): `/code` and `/code/{rev}/{path…}` with the Changes rail as the only revision control, the file sidebar's `Symbols | History` tabs, `/changes/{rev}`, and the empty and error states.
- [flake-page.md](flake-page.md) — The static `flakeInfo` read, offline Playpen evaluation, output diffs on default-bookmark pushes, and Flake page test cases.
- [file-icons.md](file-icons.md) — The Catppuccin icons of directory listings: how `FileIcon` picks one, `scripts/catppuccin-icons.mjs` and its pinned commit, the inlining safety rules, and the `--file-icon-*` tokens.
- [proposals.md](proposals.md) — Jujutsu-native Proposals: named and anonymous source refs, merge groups, CLI, schema, server merge pipeline, the project Proposals pages, and [sandbox checks](proposals.md#running-sandbox-checks).
- [embedded-subprojects.md](embedded-subprojects.md) — Repositories that belong to a parent project, starting with the wiki (implemented): paths (`owner/name+slug`), the lifecycle (create, move and delete with the parent), roles and merge rules, shared numbers and proposal list, release pins, and setting up, reading, editing and searching the wiki.
- [linked-proposals.md](linked-proposals.md) — Links between proposals of different projects: the merge gate of dependencies, the card on the proposal page, the CLI flags, and merging a proposal with its dependencies (implemented), and the design of checking a set together.
- [combined-checks.md](combined-checks.md) — Design, not implemented: pinning the proposed commit of a dependency in `flake.lock`, how Shelter recognises and updates such pins, what the sandbox runner must offer, and the experiment behind it, which also showed why a separate combined check doesn't work.
- [nix-forge-plan.md](nix-forge-plan.md) — Phased plan extending Shelter's Nix capabilities: Playpen proxy secret improvements, per-project secrets, SSH CA, more input sources, pinned dependent proposals, aarch64 checks, Hercules CI effects + `deploy-rs`, scratch runs, SCIP indices, per-proposal CVE reports, and reproducibility checks.
- [nix-forge-ux-plan.md](nix-forge-ux-plan.md) — Next-wave UX & agent-first debugging plan (Phases 5–8): surfacing SCIP/scratch/deployments/repro/CVEs in everyday pages, Playpen snapshot-backed failed-build debug sessions with structured REST/CLI/MCP access and job-scoped `shld_` tokens, per-phase build waterfalls, semantic NixOS diffs & Fleet view, `shl dev`, reverse-dependency graphs, automated bisect, live flake eval, and Release SBOMs.
- [nix-forge-phase9-plan.md](nix-forge-phase9-plan.md) — Phase 9 plan: Shelter-hosted static and pausable microVM deployments (custom prod domains, Caddy `on_demand_tls` ask endpoint, wildcard proposal previews, two-tier pause/snapshot scale-to-zero, private auth handoff, persistent `/data` volumes) plus exclusive retained closure size, FOD hash auto-fix + `tree-sitter-nix` AST edits, NixOS option provenance, `nixosTest` timelines + SVG badges, and a Playpen-backed macOS `ssh-ng://` remote Linux builder.
- [wiki-and-links-plan.md](wiki-and-links-plan.md) — The plan to build linked proposals, server commit signing, embedded subprojects, and the wiki: steps, order, the code each one changes, and the tests that finish it.
- [releases.md](releases.md) — Releases: drafts, publishing (resolve, tag check, source archive, server tag operation with a pin), the `releases` table and `shelter_archives`, RPCs and REST, the Releases pages, and what the design shows that needs CI (package builds, signed downloads, checks).
- [nix-cache.md](nix-cache.md) — The project-scoped signed Nix binary cache: `nix-cache-info`, `.narinfo`, and NAR reads under the REST path, the `shelter-cache` ed25519 key, and how a passing trunk CI job exports and publishes its outputs and their runtime closure.
- [visual-checks.md](visual-checks.md) — The required way to look at signed-in pages: a debug build (`npm run build -- --profile dev`) on a copy of `shelter-data`, a local mock GitHub through `SHELTER_DEV_GITHUB_URL` (debug builds only), omp's managed Chromium on `localhost`, and cleanup.

## Database & Treat Sync Workflow

Shelter defines its database models directly with SeaORM 2.0 (`#[sea_orm::model]`) under `src/server/entities/*.rs` and synchronizes tables non-destructively at server startup via `crate::server::db::sync_schema`.

1. Edit SeaORM entities under `src/server/entities/`, TypeIDs in `src/server/typeid.rs`, enums in `src/server/enums.rs`, or Treat RPCs/DTOs in `src/server/`.
2. Run `node scripts/treat.mjs fmt` and `npm run check` (`treat gen` + `tsc --noEmit`) to regenerate TypeScript RPC bindings in `.treat/` and check types.
3. Run `cargo test --workspace` to verify schema creation (`db::sync_schema`), SQLite foreign keys and unique constraints, composite primary keys, relation queries, and VCS project reconciliation.
