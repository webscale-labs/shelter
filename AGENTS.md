# Agent instructions

Read [agent-docs/README.md](agent-docs/README.md) at the start of each session. It indexes the SeaORM database schema architecture, TypeID/enum conventions, and development commands for Shelter.

## Core Commands

- Format Rust/TS files: `node scripts/treat.mjs fmt` (check only: `node scripts/treat.mjs fmt --check`)
- Sync Treat RPCs/schemas & typecheck TypeScript: `npm run check`
- Run Rust workspace tests: `cargo test --workspace`
