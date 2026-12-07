# Releases

Status: implemented. A release is a tag of a project with a title, Markdown notes, and downloads. Figma: page `306:7310` ("Toddframes"), desktop `306:11511` (Releases page), `306:13676` (New release), phone `306:16378` and `306:16827`.

## Model

- `releases` (`src/server/entities/release.rs`, TypeID `release`, enum `ReleaseState { draft, published }`), `UNIQUE (project_id, tag)` over drafts and published releases alike. A draft keeps the revision as typed (`trunk()`) and nothing else. Publishing records `commit_id`, `change_id`, `archive_sha256`, `archive_size`, and `published_at`. A published release never changes; only drafts are edited or deleted.
- Source archives are Treat Assets in the project's namespace, referenced by `archives` and listed in `shelter_archives (project_id, archive_id)` (`Storage::put_archive`, `read_archive`). They stay for as long as the project lives; `delete_records` releases them with the project. An archive stored by a publish that then fails stays referenced (the same bytes are reused by the retry).

## Publishing (`src/server/releases.rs`)

1. Resolve the revision to one commit (`Snapshot::resolve`): not the root commit (`409 bad_release_commit`), not conflicted (`409 release_conflicted`).
2. The tag must be absent, or already at that commit (adopted as it is, so tags pushed with `shl` can become releases); otherwise `409 tag_exists`. Server publishes never move or delete a tag.
3. Build the source archive (`Snapshot::archive`, `src/server/repo/archive.rs`): `{name}-{version}.tar.gz`, every path under `{name}-{version}/`, `name` the last segment of the project path, `version` the tag without a `v` before a digit (`/` becomes `-`). ustar with PAX headers for names over 100 bytes, mode `0644`/`0755`, symlinks kept, submodules left out, mtime the committer time, owner 0: the same commit always gives the same bytes. At most `MAX_ARCHIVE_INPUT` (256 MiB) of files (`409 archive_too_large`, checked from frame headers), within `ARCHIVE_TIMEOUT` (120 s).
4. One server operation (`publish_server`, `Authority::Server`) creates the tag (`expected: None`, so a racing push loses with `409 stale_state`) and pins the commit, so a later tag move or `prune` keeps the release's commit readable.
5. Write the row; a unique violation from a racing publish of the same tag is `409 release_exists`.

Only maintainers (`projects::can_maintain`) write releases (`403 forbidden`). Every signed-in user and API caller reads published releases and downloads archives; drafts are listed to maintainers only (others get `release_not_found`). REST reads (`ReadCaller`) also take an API token as the HTTP Basic password, so `curl --netrc` and Nix (`netrc-file` with `machine <host> password <token>`) can download archives.

## API

- RPCs: `projectReleases(path)` (`ReleaseList`: published newest first, at most 100, `total`, drafts for maintainers, `canMaintain`), `projectRelease(path, tag)` (`null` when absent), `latestRelease(path)` (the Overview's bar), `saveRelease(path, draft, tag, revision, title, notes, publish)` and `deleteReleaseDraft(path, tag)` (browser).
- REST, under `/api/v1/projects/{owner}/{name}/`: `GET releases`, `GET releases/{tag}`, `GET releases/{tag}/{file}` (the archive, `application/gzip`, immutable, `ETag` the SHA-256), `POST releases` (`ReleaseBody`, `201`), `PATCH releases/{tag}` (`ReleasePatch`, drafts only), `DELETE releases/{tag}` (drafts only, `204`).
- Each `ReleaseView` has the tagged commit (`CommitSummary`), its verified signer (`compare::signers`), the previous published release with the number of changes of `commit_id(prev)..commit_id(this)` (`Snapshot::count`, at most 1000), and its downloads.

## Pages

- `/{owner}/{project}/releases[?q=]` (`ProjectReleases`): heading with the count, a GET search over tags, titles, and notes, a maintainer's drafts, the newest matching release in full (`ReleaseCard`), older ones folded. Phones put the heading above the search, list downloads as rows, and move New release to the bottom.
- `/releases/{tag…}` (`ProjectRelease`): one release; the Overview's "What's new" links here.
- Download rows show the archive filename and a SHA-256 checksum. The checksum reveals in full on hover or keyboard focus and copies in full when activated, on both desktop and phone.
- `/releases/new[?draft=tag]` (`NewRelease`, `release-form.tsx`): tag (with the last release's tag), the revision with the commit it named at render time, title, notes, Save draft, Publish release, Delete draft.

## Not built (needs infrastructure Shelter lacks)

The design also shows flake package builds per system ("Downloads to build"), signing downloads with a release key and publishing checksums, the "Verify a download" sidebar (`shelter verify`), "Checks for this build", and `checks 8/8` next to the revision. They need a CI system and flake evaluation (F2). Downloads are the source archive only until then. The `nix profile install <archive URL>` line is built: a release whose commit has a root `flake.nix` (`has_flake`, recorded when published) shows it, with the `netrc` entry Nix needs (`NixInstall`, `release-install.tsx`).
