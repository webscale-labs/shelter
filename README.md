# Shelter

A standalone Rust + React application using the local Treat rewrite before its release packaging is complete.

## Set up a computer

Install Nix with flakes enabled, plus Node.js/npm. Check out both Shelter and `treat-rewrite`; their locations do not need to match this computer.

From Shelter's directory, run:

```sh
npm run setup -- /absolute/path/to/treat-rewrite
npm run dev
```

Open http://127.0.0.1:3000. Ctrl-C stops development. To choose another port:

```sh
npm run dev -- --address 127.0.0.1:3100
```

Do not run `npm install` or `bun install` before setup on a new computer: the manifest references local tarballs that setup creates. Setup needs network access for Nix, Cargo, and non-Treat npm dependencies. The first embedded Bun build needs substantial disk space and can take a long time.

## What setup owns

- Enters the selected checkout's pinned `nix develop` environment automatically. The other npm commands use that same environment; no manually exported variables or global `treat` installation are needed.
- Runs Treat's `artifact verify` gate to verify the ABI and bridge against current inputs. The gate reuses a matching published runtime instead of rebuilding Bun, but still runs its connected checks. Setup does not run the Biome/TypeScript verification gate.
- Builds the checkout's CLI and copies it and the verified runtime into `.treat-local`.
- Builds and packs `@treatjs/schema` and `@treatjs/vite` with `bun pm pack`. These are real built-package tarballs, not links to TypeScript source. `.treat-local/packages` is the local package store; nothing is uploaded and no registry service runs.
- Names tarballs by version and SHA-256, and records local `file:` dependencies and overrides in `package.json`, including the transitive schema dependency. Pins frontend versions to Treat's Vite peer dependencies and TypeScript to `versions.toml`.
- Links `.treat-local/source` to the supplied checkout for Cargo's relative path dependencies. Copies its Rust toolchain pin and generates the application types with `treat sync`.

Commit application source, scripts, `package.json`, `bun.lock`, `Cargo.toml`, `Cargo.lock`, and `rust-toolchain.toml`. `.treat-local`, `node_modules`, `.treat`, `dist`, and `target` are machine-local/generated and ignored. Open this directory in RustRover after setup.

Stop running Shelter commands before rerunning setup. Run the same setup command after updating Treat or moving its checkout. Setup refreshes the local packages, runtime, CLI, lockfiles, and types without replacing application code or removing added dependencies. If Treat's release version changes, update the two exact Treat versions in `Cargo.toml` as the setup diagnostic directs, then rerun setup. Rust dependencies remain linked to the selected checkout, so avoid changing it underneath a running session.

## Commands

```sh
npm run sync   # regenerate Treat's types
npm run check  # sync and type-check application TypeScript
npm run build  # current Treat release-profile build (not a D release bundle)
npm start      # run target/release/shelter with the local runtime
```

Before D is complete, `build`/`start` are local-machine workflows, not distributable deployment artifacts. Move the project by rerunning setup on the destination, not by copying binaries.

## Application files

- `src/main.rs`: application state, trusted local runtime loading, and HTTP serving.
- `src/server/welcome.rs`: Rust server function, imported as `$/welcome` in the page.
- `src/routes`: React server pages, root layout, and CSS.
- `src/components/counter.tsx`: hydrated React client component.
