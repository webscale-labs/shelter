# Agent instructions

Read [agent-docs/README.md](agent-docs/README.md) at the start of each session. It indexes the SeaORM database schema architecture, TypeID/enum conventions, and development commands for Shelter.

## Core Commands

- Format Rust/TS files: `node scripts/treat.mjs fmt` (check only: `node scripts/treat.mjs fmt --check`)
- Sync Treat RPCs/schemas & typecheck TypeScript: `npm run check`
- Run Rust workspace tests: `cargo nextest run --workspace`
- Run frontend helper tests: `npm test`

## Visual checks

Always check signed-in pages through the local mock GitHub (`SHELTER_DEV_GITHUB_URL`, debug builds only) on a copy of `shelter-data`, as [agent-docs/visual-checks.md](agent-docs/visual-checks.md) describes. Never sign in to real GitHub, ask the user to sign in, or point the shared dev server at the mock.
