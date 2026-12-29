# Project Nix binary cache

Each project serves a signed Nix binary cache of what its trunk CI built, so a caller with the
project's URL can substitute those paths instead of rebuilding them:

```nix
nix.settings.substituters = [ "https://<host>/api/v1/projects/<owner>/<name>/nix-cache" ];
nix.settings.trusted-public-keys = [ "shelter-cache-<project>:<public key from the Flake page>" ];
```

The Flake page and `.../nix-cache/public-key` give that string.

## Protocol

Reads under `/api/v1/projects/{owner}/{name}/nix-cache`, through the same `ReadCaller` as the
rest of the REST API (a session, a bearer token, or an API token as the HTTP Basic password):

| Path | Body |
| --- | --- |
| `nix-cache-info` (also the bare `nix-cache`) | `StoreDir: /nix/store`, `WantMassQuery: 1`, `Priority: 40` |
| `public-key` | the project's line for `trusted-public-keys` |
| `{path hash}.narinfo` | the signed metadata of the store path with that hash part |
| `nar/{nar hash}.nar` | the NAR bytes, `application/x-nix-nar`, cached forever |

Nix accepts any URL prefix as a substituter, so the cache lives under the project's REST path.

**Private inputs:** everyone who reads the project can read its cache, also where the build log is hidden
from them because of a private input ([Trust](combined-checks.md#trust)). What trunk builds may contain
that input's source. This is intended: the maintainers who grant an input or add a source-fetch secret are
told so in the settings.

## Signing and validation

`src/server/nix_cache.rs` renders each `.narinfo` from a validated
[`Export`](src/server/nix_cache.rs): the store path header, `URL`, `Compression: none`,
`FileHash`/`FileSize`/`NarHash`/`NarSize`, `References` and `Deriver` (base names). It is stored
unsigned. A read adds `Sig:` over Nix's fingerprint
(`1;<store path>;<nar hash>;<nar size>;<references>`), and drops the signature that rows of older
servers have.

Each project has an ed25519 key of its own (`Cache::key`), as whoever runs a project's trunk jobs
decides what its cache holds: a key for more than one project would vouch for that to the users of
the others. The key is 32 random bytes in hex, in `nix-cache-keys/<project ID>/signing.key` in the
data directory (`ProjectFiles::CacheKey`, so it goes with the project). `key_file::load_or_create`
creates it when it is first asked for, whole and only once, also with several requests or processes.
Its name, `shelter-cache-<ID>`, comes from the project ID: Nix looks keys up by name and ignores a
second one of the same name, and a project keeps its ID when it moves.

The guest never holds the key, and neither does a remote runner, which sends the same tar to
`POST /api/v1/runner/jobs/{id}/artifacts`. A trunk CI job that passes exports its built outputs, and the default dev
shell on its own if the project caches it, so that a large shell can't cost the packages their export:

- `NixSession::export` of Playpen's `playpen-nix` dumps each output's runtime closure as
  NARs and writes a tar of `manifest.json` plus `nar/<hash>.nar`. The manifest has an entry for each
  store path, at most 4096. Those with the same contents name the same NAR, which the tar has once.
- The host writes that tar to a temporary file, at most 2 GiB, never to memory.
- `nix_cache::Bundle::open` validates the whole file before anything is published: regular files
  with the expected names only, canonical store paths, Nix base32 hashes, sizes, references, and
  each NAR hashed against the manifest as it is read. It keeps each NAR's offset, not its bytes.
- `Bundle::entry` then reads one NAR at a time and checks it again, and `nix_cache::publish`
  stores it. So publishing needs the memory of the largest NAR, at most 512 MiB.

An incomplete or mismatched export is rejected whole, whichever entry is bad; nothing is stored
from a manifest that the NAR bytes do not confirm. Publication failures go to the build log.

## Not the build cache

The CI runner keeps two caches of its own under `<data>/playpen`, which only its virtual machines
read ([operations](../docs/operations.md#caches-and-disk-use)):

| | This cache | Build cache | Public cache |
| --- | --- | --- | --- |
| Holds | the packages of trunk that build, with their runtime closure | everything trunk jobs built, passing or failing, such as compiled dependencies | downloads from public caches and sources |
| For | users of the project, over HTTP | later CI jobs of the project | CI jobs of every project |
| Trust | signed with the project's key | unsigned; imported without signature checks | the signatures of its origin |
| Removed | by a maintainer's [cleanup](#cleanup), and with the project | when full, or with `shelter-server clear-build-cache <project>` | when full |

Publishing never reads either of them on the host: the export comes from the job's virtual machine
and gets the validation above. But a job may have built a package from build-cache entries, so what
it publishes is only as trustworthy as the project's earlier trunk commits.

## Storage

`shelter_nars(project_id, nar_hash, narinfo, nar_id, created_at)` records each entry; the NAR
bytes are an Asset in the project's namespace under the `nars` referrer. A store path keeps the first NAR it got: another
one, of a build that isn't reproducible, is dropped, and `put_nar` gives the one that is held, which is
what the build is recorded with. `shelter_nar_derivers(project_id, path_hash, derivation)` has every
derivation that a path was published as an output of; the narinfo names only the first. Reads and writes are in `src/server/cache_storage.rs` (`put_nar`, `read_narinfo`,
`read_nar`).

A passing trunk build also records the outputs it published in
`shelter_builds(project_id, commit_id, kind, attr, system, store_path, nar_hash, nar_sha256,
nar_size, created_at)`, keyed by the exact commit, so a release can pin them as package
downloads (see [releases.md](releases.md)). For a commit that didn't pass, a cache job records only the closures. `attr`/`system` are the flake output's attribute and
Nix system; the output's deriver is matched to the build manifest to tell a top-level package
output from its runtime closure.

A trunk job that passes adds what changed since the last build that passed (`unbuilt_packages` in
`ci_automation.rs`). If the cache then lacks other packages of trunk (or the cached dev shell), also after a build
that failed or timed out, a job of the kind `cache` follows once no trunk job of the push waits or runs, so that its effects are
queued first (`queue_cache_jobs`). It adds them one by one, each in an export of its own. Such a job starts
after everything but reproducibility checks, gives way like those when a build, check or effect waits, also one
that runs already and waits for this server's slot (`Runner::urgent_slot`), and
ends after 30 minutes or 64 derivations; what is left gets another job. It is of a trunk commit, so it may
publish and write the build cache like a trunk job.

`finished` queues the next one after every cache job that is over, however it ended. `sandbox_jobs.cache_failures`
counts those in a row that neither added a derivation nor counted as a try of one; at three, only a new build of
trunk goes on. `queue_missing_cache_jobs` does the same at the start of the server and every hour, for what a server
that stopped between two steps left. While someone clears the build cache, no job gets anything to add.

`shelter_exports(project_id, derivation, published, tries, tried_at)` says what is there
(`Storage::missing_exports`): a derivation counts as there once a job published it with all its outputs, until
a cleanup removes one of them. The manifest's `drv_outputs` has the store paths of all outputs; a derivation
missing there, such as from an older image, never counts as complete. A job records what it added at its end. If
it was interrupted, the next look finds the derivations that the cache has with all outputs and their closures,
and records them, also as builds of the commit (`missing_from_cache`). A failure never undoes that. Those with the
fewest failed tries come first, and of these the ones that waited longest. Only what a job really attempted
counts as a try. A failure after the job's first derivation ends the job and doesn't count, as the VM may be
at fault; the next job starts with that derivation. `error` keeps the reason for the Flake page. After three,
a derivation is left alone, until `run_trunk_checks` ("Run checks" on the Flake page of trunk) starts the
count again. An export that can't be stored whole records nothing.

No `shelter_builds` row is without its NAR: recording skips a build whose NAR isn't there, a cleanup
deletes the rows with the NARs, and publishing a release checks the NARs of its packages in the
transaction that writes the release.

`shelter_closure_snapshots` has the runtime closure of each package that a trunk or proposal job built.
Recording one keeps the newest 64 of that output, the newest that trunk built, and those of releases.

The closure explorer shows for each path what it frees: the size of all paths that leave the closure if
nothing refers to this one (`ClosureSnapshot::freed`). It is counted from the package's own output. The
references come from the snapshot, or from the cache for a large closure. If one is unknown or can't be
right, such as a cycle, no path has a number.

## Cleanup

`run_binary_cache_gc` removes the NARs that nothing reaches through the `References` of these roots
(`plan_cleanup` in `ci_cache.rs`, `Storage::plan_cache_cleanup`):

- the builds of releases, and the paths that releases pinned;
- the builds of the last N commits that have any;
- the outputs of every derivation in the manifests of these commits and in trunk's newest manifest for
  each system. CI builds only what changed, so an unchanged package has no newer build;
- the newest build of each output that this manifest names, which covers one that doesn't evaluate now.

A build names one output, so the roots grow by the other outputs of the same derivations.

The plan and the deletion share a write transaction, which refuses with `cache_busy` while a trunk or
cache job has the status `running`: its NARs are stored one by one, and recorded when all are there. The client
sends the count that its preview showed, and gets `cache_changed` if more would go.
