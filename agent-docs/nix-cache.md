# Project Nix binary cache

Each project serves a signed Nix binary cache of what its trunk CI built, so a caller with the
project's URL can substitute those paths instead of rebuilding them:

```nix
nix.settings.substituters = [ "https://<host>/api/v1/projects/<owner>/<name>/nix-cache" ];
nix.settings.trusted-public-keys = [ "shelter-cache:<public key from the server log>" ];
```

The server logs `Nix binary cache public key` with that string at start, and keeps the key in
`nix-cache.key` in the data directory (32 random bytes, hex).

## Protocol

Reads under `/api/v1/projects/{owner}/{name}/nix-cache`, through the same `ReadCaller` as the
rest of the REST API (a session, a bearer token, or an API token as the HTTP Basic password):

| Path | Body |
| --- | --- |
| `nix-cache-info` (also the bare `nix-cache`) | `StoreDir: /nix/store`, `WantMassQuery: 1`, `Priority: 40` |
| `{path hash}.narinfo` | the signed metadata of the store path with that hash part |
| `nar/{nar hash}.nar` | the NAR bytes, `application/x-nix-nar`, cached forever |

Nix accepts any URL prefix as a substituter, so the cache lives under the project's REST path.

## Signing and validation

`src/server/nix_cache.rs` holds a process-wide ed25519 key (`shelter-cache`) and renders each
`.narinfo` from a validated [`Export`](src/server/nix_cache.rs): the store path header, `URL`,
`Compression: none`, `FileHash`/`FileSize`/`NarHash`/`NarSize`, `References` and `Deriver` (base
names), and `Sig:` over Nix's fingerprint
(`1;<store path>;<nar hash>;<nar size>;<references>`).

The guest never holds the key. A trunk CI job that passes exports its built outputs:

- `shelter-ci-export-cache [DRV…]` (in `nix/ci-guest.nix`) dumps each output's runtime closure as
  NARs and writes a tar of `manifest.json` plus `nar/<hash>.nar`.
- The host reads it (`ci_guest::export_cache`), validates every entry (`nix_cache::parse_bundle`
  and `nix_cache::Entry::new`: canonical store paths, Nix base32 hashes, sizes, references,
  re-hashing each NAR against the manifest), then signs and stores each (`nix_cache::publish`).

An incomplete or mismatched export is rejected whole; nothing is signed from a manifest that the
NAR bytes do not confirm. Publication failures go to the build log.

## Storage

`shelter_nars(project_id, nar_hash, narinfo, nar_id, created_at)` records each entry; the NAR
bytes are an Asset in the project's namespace under the `nars` referrer, kept as long as the
project lives. Reads and writes are in `src/server/storage.rs` (`put_nar`, `read_narinfo`,
`read_nar`).

A passing trunk build also records the outputs it published in
`shelter_builds(project_id, commit_id, kind, attr, system, store_path, nar_hash, nar_sha256,
nar_size, created_at)`, keyed by the exact commit, so a release can pin them as package
downloads (see [releases.md](releases.md)). `attr`/`system` are the flake output's attribute and
Nix system; the output's deriver is matched to the build manifest to tell a top-level package
output from its runtime closure.
