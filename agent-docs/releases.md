# Releases

Status: implemented. A release is a tag of a project with a title, Markdown notes, and downloads. Figma: page `306:7310` ("Toddframes"), desktop `306:11511` (Releases page), `306:13676` (New release), phone `306:16378` and `306:16827`.

## Model

- `releases` (`src/server/entities/release.rs`, TypeID `release`, enum `ReleaseState { draft, published }`), `UNIQUE (project_id, tag)` over drafts and published releases alike. A draft keeps the revision as typed (`trunk()`), its package selection (`packages`: `[{ "attr", "system" }]`), and its choice of a wiki version (`wiki`: `{ "kind", "name" }`); publishing resolves the revision, pins each selected build into an immutable `artifacts` manifest, and records `commit_id`, `change_id`, `archive_sha256`, `archive_size`, and `published_at`. A published release changes only in its wiki version; everything else is edited, and a release deleted, only while it is a draft.
- `release_subproject_pins` (`src/server/entities/release_subproject_pin.rs`) holds the version of the wiki that a published release shows: a bookmark of the wiki, or a fixed commit. [embedded-subprojects.md](embedded-subprojects.md#release-pins) describes what a release pins and how the pin protects the bookmark.
- Source archives are Treat Assets in the project's namespace, referenced by `archives` and listed in `shelter_archives (project_id, archive_id)` (`Storage::put_archive`, `read_archive`). They stay for as long as the project lives; `delete_records` releases them with the project. An archive stored by a publish that then fails stays referenced (the same bytes are reused by the retry).

## Publishing (`src/server/releases.rs`)

1. Find the version of the wiki to show (`release_pins::plan`), when the project has a wiki. What can be refused here is in [embedded-subprojects.md](embedded-subprojects.md#release-pins).
2. Resolve the revision to one commit (`Snapshot::resolve`): not the root commit (`409 bad_release_commit`), not conflicted (`409 release_conflicted`).
3. The tag must be absent, or already at that commit (adopted as it is, so tags pushed with `shl` can become releases); otherwise `409 tag_exists`. Server publishes never move or delete a tag.
4. Build the source archive (`Snapshot::archive`, `src/server/repo/archive.rs`): `{name}-{version}.tar.gz`, every path under `{name}-{version}/`, `name` the last segment of the project path, `version` the tag without a `v` before a digit (`/` becomes `-`). ustar with PAX headers for names over 100 bytes, mode `0644`/`0755`, symlinks kept, submodules left out, mtime the committer time, owner 0: the same commit always gives the same bytes. At most `MAX_ARCHIVE_INPUT` (256 MiB) of files (`409 archive_too_large`, checked from frame headers), within `ARCHIVE_TIMEOUT` (120 s).
5. Store the archive, then create the tag (`expected: None`, so a racing push loses with `409 stale_state`) and pin the commit in one server operation (`publish_server`, `Authority::Server`), so a later tag move or `prune` keeps the release's commit readable.
6. Create the wiki's bookmark at the wiki's trunk, if the release needs it, or pin the commit of a fixed change in the wiki (`release_pins::prepare`).
7. Write the row and the pin of the wiki (`release_pins::store`) in one transaction. It fails if the wiki's bookmark changed since step 1 (`409 stale_state`). A unique violation from a racing publish of the same tag is `409 release_exists`.

Steps 1 to 4 write nothing. The others share no transaction, but publishing again after a failure at any point succeeds: the archive has the same bytes, the tag is adopted (step 3), and so is the wiki's bookmark (step 1). The bookmark comes last before the row, because nothing protects it until the row and its pin exist, and a second try adopts it wherever it is by then.

### Package downloads

A release may pin flake packages, as the NAR of each output built at the release's exact commit. The trunk CI records every output it publishes in `shelter_builds` (see [nix-cache.md](nix-cache.md)); a draft's `packages` names `packages.<system>.<attr>` outputs, each resolved against the builds of the resolved commit. A selection whose package has no build at that commit is `409 build_not_ready` naming it, so a release never attaches a different commit's build. Publishing pins the resolved `{ attr, system, store_path, nar_hash, nar_sha256, size }` into `artifacts`, which never changes: a later tag move or revision can't swap a build underneath a published release. Each pinned artifact is a `ReleaseDownload` named `<attr>-<system>.nar`, `store_path` set so a caller can `nix copy` it from the project's binary cache.

Only maintainers (`projects::can_maintain`) write releases (`403 forbidden`). Everyone who may read the project ([project-visibility.md](project-visibility.md)) reads its published releases and downloads archives; drafts are listed to maintainers only (others get `release_not_found`). REST reads (`ReadCaller`) also take an API token as the HTTP Basic password, so `curl --netrc` and Nix (`netrc-file` with `machine <host> password <token>`) can download archives.

## API

- RPCs: `projectReleases(path)` (`ReleaseList`: published newest first, at most 100, `total`, drafts for maintainers, `canMaintain`), `projectRelease(path, tag)` (`null` when absent), `latestRelease(path)` (the Overview's bar), `releaseBuilds(path, revision)` (a maintainer's choices for the form: the packages a build of `revision` recorded), `releaseWikiBookmarks(path)` (the bookmarks of the wiki for the forms, `null` without a wiki or for a viewer who isn't a maintainer), `previewReleaseWiki(path, tag, wiki)` (what a release would show of the wiki, without writing anything), the form action `saveReleaseWiki` (`ReleaseWikiForm`: `path`, `tag`, `wiki`, for a published release), the form action `saveRelease` (`ReleaseForm`: `path`, `draft` tag or `null`, `tag`, `revision`, `title`, `notes`, `packages`, `wiki`, `publish`; refused fields are field issues; it redirects to the release once published, else to the list), and `deleteReleaseDraft(path, tag)` (browser).
- REST, under `/api/v1/projects/{owner}/{name}/`: `GET releases`, `GET releases/{tag}`, `GET releases/{tag}/{file}` (the source archive, `application/gzip`, or a pinned package's NAR, `application/x-nix-nar`; both immutable, `ETag` the SHA-256), `POST releases` (`ReleaseBody`, `201`), `PATCH releases/{tag}` (`ReleasePatch`, for a draft, or with only `wiki` for a published release, else `409 release_published`), `DELETE releases/{tag}` (drafts only, `204`).
- Each `ReleaseView` has the tagged commit (`CommitSummary`), its verified signer (`compare::signers`), the previous published release with the number of changes of `commit_id(prev)..commit_id(this)` (`Snapshot::count`, at most 1000), its downloads, its `wiki` version with the commit that it shows now (`wikiCommit`, for a published release), and (for a draft) its selection with whether each package has a build at the revision.
- `shelter_proto::rest` has the client types of the wiki version (`WikiVersion`, `SetReleaseWiki`, `Release`). `shl` has no release command yet.

## Pages

- `/{owner}/{project}/releases[?q=]` (`ProjectReleases`): heading with the count, a GET search over tags, titles, and notes, a maintainer's drafts, the newest matching release in full (`ReleaseCard`), older ones folded. Phones put the heading above the search, list downloads as rows, and move New release to the bottom.
- `/releases/{tag…}` (`ProjectRelease`): one release; the Overview's "What's new" links here.
- A release shows its wiki version: the bookmark with the change it is at, or the fixed change. Maintainers get a button that opens the same field as in the form (`src/components/release-wiki.tsx`), also for a release without a version. The commit links to the wiki's own change page. The version itself gets its link with the wiki's reader (W1).
- Download rows show the archive filename and a SHA-256 checksum. The checksum reveals in full on hover or keyboard focus and copies in full when activated, on both desktop and phone.
- `/releases/new[?draft=tag]` (`NewRelease`, `release-form.tsx`): tag (with the last release's tag), the revision with the commit it named at render time, title, notes, the wiki version when the project has a wiki, a package selection offered from the builds of the revision, Save draft, Publish release, Delete draft.

## Not built (needs infrastructure Shelter lacks)

The design also shows signing downloads with a release key and publishing checksums, the "Verify a download" sidebar (`shelter verify`), "Checks for this build", and `checks 8/8` next to the revision. They need a release-signing key and a verify tool. Package downloads are built: a passing trunk build records its outputs in `shelter_builds`, and a release pins the builds of its exact commit. The `nix copy --from <cache>` line copies the pinned store paths from the project's binary cache, and `nix profile install <archive URL>` (a release whose commit has a root `flake.nix`, `has_flake`) installs the source archive as a flake, with the `netrc` entry Nix needs (`NixInstall`, `release-install.tsx`).
