# Shelter Agent Documentation

This directory documents Shelter's SeaORM database architecture, entity relationships, and integration conventions with Treat.

## Index

- [database-schemas.md](database-schemas.md) — Architecture and inventory of all SeaORM 2.0 entities (17 ERD entities + `server_invites`), composite primary keys, TypeID `DeriveValueType` newtypes, native `DeriveActiveEnum` enums, SQL foreign keys/unique constraints, `db::sync_schema` startup synchronization, and Treat-module discovery rules.
- [authentication.md](authentication.md) — `treat-auth` GitHub OAuth2 integration, server-backed sessions, `SHELTER_ADMIN_GITHUB_LOGINS` bootstrap, `server_invites` allowlist, GitHub profile/email sync, and `SignedIn`/`Admin`/`Visitor`/`ApiCaller` guards.
- [project-reads.md](project-reads.md) — Project read APIs (refs, revisions, commits, files, diffs, conflicts, `flake.nix`): `jj-lib` on the server through a custom backend and per-project jj repo cache, the internal `Snapshot` API with `at_op`, its limits, Treat RPCs, and the JSON REST API under `/api/v1`, outside the protocol.
- [flake-page.md](flake-page.md) — Handoff for building the Flake page: the static `flakeInfo` RPC and REST `flake/{rev}` data (`FlakeView`, `NixValue`, lock graph), what needs evaluation (F2) and can't be shown yet, the `nealol/flake-states` test bookmarks and how to recreate them, and the parser's stack-safety rule.
- [proposals.md](proposals.md) — Design spec for jujutsu-native Proposals: named & anonymous (`pr-<N>`) source refs, Tier 2 choke-point Merge Groups, `shl pr` CLI flow, SeaORM schema changes, server-side merge + auto-rebase pipeline, and draft Web UI walkthrough; plus the backend implementation plan (decisions D1–D4, codebase amendments G1–G10, milestones P0–P7).

## Database & Treat Sync Workflow

Shelter defines its database models directly with SeaORM 2.0 (`#[sea_orm::model]`) under `src/server/entities/*.rs` and synchronizes tables non-destructively at server startup via `crate::server::db::sync_schema`.

1. Edit SeaORM entities under `src/server/entities/`, TypeIDs in `src/server/typeid.rs`, enums in `src/server/enums.rs`, or Treat RPCs/DTOs in `src/server/`.
2. Run `node scripts/treat.mjs fmt` and `npm run check` (`treat sync` + `tsc --noEmit`) to regenerate TypeScript RPC bindings in `.treat/` and check types.
3. Run `cargo test --workspace` to verify schema creation (`db::sync_schema`), SQLite foreign keys and unique constraints, composite primary keys, relation queries, and VCS project reconciliation.
