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

**Private inputs:** everyone who reads the project can read its cache, also where the build log is hidden
from them because of a private input ([Trust](combined-checks.md#trust)). What trunk builds may contain
that input's source. This is intended: the maintainers who grant an input or add a source-fetch secret are
told so in the settings.

## Signing and validation

`src/server/nix_cache.rs` holds a process-wide ed25519 key (`shelter-cache`) and renders each
`.narinfo` from a validated [`Export`](src/server/nix_cache.rs): the store path header, `URL`,
`Compression: none`, `FileHash`/`FileSize`/`NarHash`/`NarSize`, `References` and `Deriver` (base
names), and `Sig:` over Nix's fingerprint
(`1;<store path>;<nar hash>;<nar size>;<references>`).

The guest never holds the key, and neither does a remote runner, which sends the same tar to
`POST /api/v1/runner/jobs/{id}/artifacts`. A trunk CI job that passes exports its built outputs, and the default dev
shell on its own if the project caches it, so that a large shell can't cost the packages their export:

- `NixSession::export` of Playpen's `playpen-nix` dumps each output's runtime closure as
  NARs and writes a tar of `manifest.json` plus `nar/<hash>.nar`.
- The host writes that tar to a temporary file, at most 2 GiB, never to memory.
- `nix_cache::Bundle::open` validates the whole file before anything is published: regular files
  with the expected names only, canonical store paths, Nix base32 hashes, sizes, references, and
  each NAR hashed against the manifest as it is read. It keeps each NAR's offset, not its bytes.
- `Bundle::entry` then reads one NAR at a time and checks it again, and `nix_cache::publish` signs
  and stores it. So publishing needs the memory of the largest NAR, at most 512 MiB.

An incomplete or mismatched export is rejected whole, whichever entry is bad; nothing is signed
from a manifest that the NAR bytes do not confirm. An export whose manifest lists the same NAR for
two store paths is rejected too. Publication failures go to the build log.

## Not the build cache

The CI runner keeps two caches of its own under `<data>/playpen`, which only its virtual machines
read ([operations](../docs/operations.md#caches-and-disk-use)):

| | This cache | Build cache | Public cache |
| --- | --- | --- | --- |
| Holds | the packages of passing trunk jobs, with their runtime closure | everything trunk jobs built, passing or failing, such as compiled dependencies | downloads from public caches and sources |
| For | users of the project, over HTTP | later CI jobs of the project | CI jobs of every project |
| Trust | signed with `shelter-cache` | unsigned; imported without signature checks | the signatures of its origin |
| Removed | with the project | when full, or with `shelter-server clear-build-cache <project>` | when full |

Publishing never reads either of them on the host: the export comes from the job's virtual machine
and gets the validation above. But a job may have built a package from build-cache entries, so what
it publishes is only as trustworthy as the project's earlier trunk commits.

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
