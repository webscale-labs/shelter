# Embedded Subprojects and Wikis (Design)

Status: Paths (S1), the lifecycle (S2), and roles and rules (S3) are implemented: a subproject path is valid everywhere, a subproject moves and goes with its parent, and it follows the parent's roles and merge rules, but nothing creates one for users yet. The rest is design. The steps to build it are in [wiki-and-links-plan.md](wiki-and-links-plan.md). An embedded subproject is a repository that belongs to a parent project and has its own changes, bookmarks, and operation log. The wiki is the first kind, and the only one planned so far.

## Decisions

| Topic | Decision |
| --- | --- |
| Storage | A subproject is its own repository, not a directory of the parent. Docs of an old release can change without touching the code's history. |
| Address | `owner/parent+slug`, such as `nea/shelter+wiki`. `+` is not valid in a project name, so no existing project can clash. A `.` separator would be ambiguous: `nea/foo.js` is a valid project name. |
| Permissions | Always the parent's. A subproject has no owner or collaborators of its own. |
| Release pins | A release pins each subproject to a bookmark or to a change. |
| Proposals | Listed with the parent's proposals under one number sequence, with a system tag for the subproject. |
| First version | Only the `wiki` kind, at most one per project, created with "Set up wiki". Subprojects can't contain subprojects. |

## Data model

- The path says that a project is a subproject and which parent it has. `projects.parent_id` is derived from the path, because the server rebuilds missing `projects` rows from the stored paths at startup.
- A subproject never exists without its parent. The storage insert requires the parent in the same statement. Moving or renaming the parent moves its subprojects, and deleting it deletes their stored repositories, in the same transaction, whatever deletion the subproject has scheduled or cancelled itself. The `projects` rows follow in a second transaction; after a stop between the two, `projects::reconcile` repairs them at the next start.
- `subprojects::create` (`src/server/subprojects.rs`) creates an empty subproject in the parent's object format. It has no route or RPC; "Set up wiki" (W1) will call it.
- A maintainer of the parent can schedule the deletion of a subproject by itself, with the seven-day delay of a project.
- The kind follows from the slug while `wiki` is the only one. When a project may have two subprojects of one kind, `ProjectConfig` gains an optional kind that defaults to the slug, so existing wikis need no migration.
- `is_valid_project_path` (`crates/shelter-proto/src/http.rs`) accepts one `+` with a valid slug after the name, and `SubprojectKind` maps the slug to its kind. `Registry::create` and `Registry::update` refuse to create a project with a `+`, to move one to such a path, and to move a subproject by itself. The path rules are in `docs/protocol/specification.md` §2.9.
- `projects::governing` resolves a project to the one that holds its owner, collaborators, and merge rules: its parent, or itself. `projects::role_of` (and so `can_maintain` and `project_admin`), `maintainer_ids`, and `merge_rules` use it, and so does the list of people an issue can be assigned to. They read the parent's rows on each request, so a change there holds in the subproject at once.
- The owner, collaborators, `trunk_merge_*`, and `trunk_moved_by_admin_push` of a subproject's own rows are never used. Adding a collaborator to a subproject fails, and so does saving a merge rule on its settings page. Both errors name the parent.
- The description and the trunk bookmark are the subproject's own. As in any project, a maintainer changes the first, and a project admin the second.
- Project lists (home, command palette, profiles, and the protocol's listing) leave subprojects out in their queries, so pages stay full. Only the listing for `projects::reconcile` has them (`Listing::WithSubprojects`).

### Release pins

`release_subproject_pins`: `release_id`, `subproject_id`, and either `bookmark` or `change_id` with `commit_id`. `UNIQUE (release_id, subproject_id)`.

| Pin | Readers see | Use |
| --- | --- | --- |
| Bookmark | The bookmark's current target, so docs can still be corrected | Supported releases (default) |
| Change | The recorded `commit_id` | Releases whose docs are finished |

A change ID alone is not a frozen pin, because rewriting the change gives it a new commit. The pin therefore records the commit, which must also be kept from pruning like other pinned commits.

Publishing release `v0.4.2` creates the wiki bookmark `v0.4.2` at the wiki's trunk and pins the release to it. The release form lets a maintainer choose another bookmark or a change. If the bookmark already exists, publishing pins it where it is. The pin of a published release can still change, because releases older than the wiki have none.

The release and the wiki bookmark live in different stores, so they can't share a transaction. Publishing must be safe to retry after a failure between the two.

## Proposals

- A subproject's proposals are its own work items, but it takes their numbers from the parent's sequence. The hidden ref `pr-N` lives in the subproject's repository. `closes #N` refers to the parent's issues.
- The tag is derived from the project the proposal belongs to. It is not a `labels` row, so nobody can remove it or set it wrongly.
- The parent's proposal list gains the filter **All / Code / Wiki**, with one entry per subproject.
- `shl pr` in a subproject checkout works on that subproject. `shl pr N` for a proposal of another repository of the same parent is refused, naming the right one.
- A docs change that goes with a code change is a second proposal that depends on the first. See [linked-proposals.md](linked-proposals.md).

### Merge rules

Subprojects use the parent's merge role, approval, signature, and conflict rules, and its rule for direct pushes to trunk, with two differences:

- **Pinned bookmarks are protected** (R1, not implemented). Today only the default bookmark restricts direct pushes ([proposals.md](proposals.md), D1). A bookmark that a published release pins needs the same restriction. Otherwise any signed-in user could change published docs without review.
- **A wiki doesn't require checks.** It may have no flake, so the parent's required checks could never pass. The server queues no sandbox job for a wiki, neither for its trunk and proposals nor for its Flake page, and nobody can start one.

## Wiki

### Reading

- The Wiki tab opens the latest release's pinned version, or trunk when there is no release.
- The version selector lists releases, trunk, and a field for any change ID. All of them refer to the wiki's history.
- The page tree comes from the folders and Markdown files. Search covers the selected version.

### Editing on the web

1. **Edit page** targets the version being read. A version pinned to a change is read-only.
2. The editor has Write, Preview, and Side by side modes, and a field that describes the change.
3. **Propose edit** opens an anonymous proposal. When the author already has an open proposal for the same bookmark, it can add to that one instead, so an edit of several pages stays together.
4. **Commit** moves the bookmark directly. It follows the rules of a direct push: a project admin, and only when the project allows it.

Shelter signs web edits with its own key. A project that requires signed changes and accepts user keys only shows the CLI steps instead of the editor.

### Editing locally

```sh
shl clone nea/shelter+wiki
shl pr                 # propose to the wiki's trunk
shl pr --to v0.4.2     # propose to an older release's docs
```

The default destination is `shelter-wiki`. It is a separate checkout: cloning the parent doesn't download the wiki, and `shl clone` mentions that there is one.

## Figma changes

The [wireframe](https://www.figma.com/design/kvt8GNnser5LBXjxyDZHOH/Shelter?node-id=131-773) predates this design and keeps the wiki in `docs/wiki/`.

- File paths lose the `docs/wiki/` prefix, and the note about `docs/wiki/` goes.
- "Commit straight to trunk" names the bookmark being edited.
- The New release page gains the wiki version field.
- The proposal list gains the tag and the filter.

## Open questions

1. Which kinds come after the wiki, and can users define their own? Each kind chooses its page, whether publishing creates a bookmark, and whether checks are required.
2. Should a docs fix for an old release offer to propose the same change to trunk?
