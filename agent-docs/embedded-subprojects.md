# Embedded Subprojects and Wikis (Design)

Status: Paths (S1), the lifecycle (S2), roles and rules (S3), shared proposals (S4), release pins (R1), and setting up, reading (W1), editing (W2), and searching (W3) a wiki are implemented: a subproject path is valid everywhere, a subproject moves and goes with its parent, follows the parent's roles and merge rules, shows its proposals with the parent's, each release of the parent can pin a version of its wiki, and the parent's Wiki tab shows and searches the pages of each version and edits them. The steps to build it are in [wiki-and-links-plan.md](wiki-and-links-plan.md). An embedded subproject is a repository that belongs to a parent project and has its own changes, bookmarks, and operation log. The wiki is the first kind, and the only one planned so far.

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
- Creating, moving, and deleting any project runs in a task of its own (`projects::create`, `update`, `delete_due`, and `subprojects::create`), so a request that is dropped still writes the rows. A project or subproject whose row can't be written is deleted again, so it can be created once more. The row of a deleted subproject can stay behind if its deletion fails. The parent's pages leave out a row that storage has no project for (`subprojects::family`), and a new wiki can take its path.
- `subprojects::create` (`src/server/subprojects.rs`) creates an empty subproject in the parent's object format. Only "Set up wiki" ([below](#setting-up)) calls it.
- A maintainer of the parent can schedule the deletion of a subproject by itself, with the seven-day delay of a project.
- The kind follows from the slug while `wiki` is the only one. When a project may have two subprojects of one kind, `ProjectConfig` gains an optional kind that defaults to the slug, so existing wikis need no migration.
- `is_valid_project_path` (`crates/shelter-proto/src/http.rs`) accepts one `+` with a valid slug after the name, and `SubprojectKind` maps the slug to its kind. `Registry::create` and `Registry::update` refuse to create a project with a `+`, to move one to such a path, and to move a subproject by itself. The path rules are in `docs/protocol/specification.md` §2.9.
- `projects::governing` resolves a project to the one that holds its owner, collaborators, and merge rules: its parent, or itself. `projects::role_of` (and so `can_maintain` and `project_admin`), `maintainer_ids`, and `merge_rules` use it, and so does the list of people an issue can be assigned to. They read the parent's rows on each request, so a change there holds in the subproject at once.
- The owner, collaborators, `trunk_merge_*`, and `trunk_moved_by_admin_push` of a subproject's own rows are never used. Adding a collaborator to a subproject fails, and so does saving a merge rule for it. Both errors name the parent.
- The description and the trunk bookmark are the subproject's own. As in any project, a maintainer changes the first, and a project admin the second. The parent's settings page has a section for them, with the wiki's deletion (`src/server/settings_wiki.rs`, `src/components/settings-wiki.tsx`).
- Project lists (home, command palette, profiles, and the protocol's listing) leave subprojects out in their queries, so pages stay full. Only the listing for `projects::reconcile` has them (`Listing::WithSubprojects`). The protocol's `GET` of a project names its subprojects, so `shl project delete` can say what goes too.

### Release pins

`release_subproject_pins`: `release_id`, `subproject_id`, and either `bookmark` or `change_id` with `commit_id`. The primary key is `(release_id, subproject_id)`, so a release has at most one pin for each subproject. The code is `src/server/release_pins.rs`.

| Pin | Readers see | Use |
| --- | --- | --- |
| Bookmark | The bookmark's current target, so docs can still be corrected | Supported releases (default) |
| Change | The recorded `commit_id` | Releases whose docs are finished |

A change ID alone is not a frozen pin, because rewriting the change gives it a new commit. The pin therefore records the commit, which the wiki keeps from being pruned like other pinned commits, also after the release gets another pin. Only an operator's `shelter-server unpin` lets it go.

Saving a fixed version again keeps the recorded commit as long as it names the same change, also with a bookmark or a revset. So a client can write back the version it read. To move the release to another commit of the change, name that commit by its ID: `{ "kind": "change", "name": "<commit ID>" }`. The dialog shows both commits of a rewritten change and keeps the old one until the maintainer picks the current one.

A maintainer names the version (`WikiVersion`, `{ kind, name }`) in the release form, with REST, or on a published release:

| `kind` | `name` | Pins |
| --- | --- | --- |
| `tag` (default) | — | The wiki bookmark with the tag's name. It is created at the wiki's trunk if the wiki doesn't have it, and otherwise pinned where it is. |
| `bookmark` | A bookmark, which must exist, except for the tag's name: that is the same as `tag` | That bookmark |
| `change` | A change ID, or any revision of the wiki that names one commit | That commit, or the one that the release already shows of the same change |
| `none` | — | Nothing |

A draft keeps the choice as JSON in `releases.wiki`, and it is checked when the draft is published. What the default gives depends on the wiki:

| Wiki | Publishing without a choice |
| --- | --- |
| No wiki, or a wiki without bookmarks | No pin, since there are no docs |
| The tag can't be a bookmark: `pr-N` and `pr-N/…`, or `v1/x` when the wiki has `v1` | `409 wiki_version_required`: the maintainer has to choose |
| The wiki has bookmarks, but no trunk | `409 wiki_version_required` |
| Trunk, or the bookmark with the tag's name, has conflicts | `409 wiki_conflicted`, as for a conflicted version that is named |

The other refusals are `400 bad_wiki_version`, `404 wiki_not_found`, and `404 wiki_version_not_found`.

**Unreviewed docs.** Any signed-in user can push a bookmark with the name of a future tag, and publishing takes it as it is. So the form, the dialog, and the wiki page warn when the version has a commit that is neither in the history of the wiki's trunk nor came in by a merged proposal, whatever bookmark that went to: each merge needs the same role, approvals, and checks. A direct push to a release's bookmark brings the warning back, also below later merges. The preview has this as `unreviewed`, and a release as `wikiUnreviewed`, for every kind of version.

**Releases of the wiki.** A subproject has no releases of its own. Writing one is `400 no_releases`, and its list is empty.

**Changing a pin.** The pin is the only part of a published release that can change, because releases older than the wiki have none. Only maintainers of the parent change it. `none` drops it.

**Deletion.** Pins go with their wiki and with their release, which goes only with its project. The releases of a deleted wiki have no version then. A wiki that is created again later is another project, so it starts without pins, also when it has the same bookmarks. A draft keeps its choice, which has to exist in the new wiki. A move of the parent changes nothing.

**Publishing order.** The release and the wiki bookmark live in different stores, so they can't share a transaction. The bookmark is created after everything else but the release row, and the row and the pin are written in one transaction. A failure in between leaves an ordinary bookmark, which a second try pins where it is. The module documentation of `src/server/releases.rs` has all steps.

**Races.** The transaction of the pin reads the wiki's latest operation and refuses a bookmark that has moved or gone since it was looked up (`409 stale_state`). A push or a merge reads the pins, and its operation is written only if they are still the same (`Storage::publish_op_under`). So whichever comes first, a stored pin has its bookmark, and the bookmark is protected. This also holds between several server processes.

## Proposals

- A subproject's proposals are its own work items, but it takes their numbers from the parent's sequence, so `#N` names one issue or proposal of the parent and its subprojects (`next_work_item_scoped_id` in `src/server/db.rs`). A subproject has no issues of its own: creating one there fails and names the parent, and `closes #N` refers to the parent's issues.
- The hidden ref `pr-N` lives in the subproject's repository, with the proposal's number. A repository therefore has gaps in its `pr-N` refs, and a clone of the parent can't fetch the wiki's.
- The tag is derived from the project the proposal belongs to (`ProposalSummary.repo`). It is not a `labels` row, so nobody can remove it or set it wrongly.
- The parent's proposal list, with its counts, authors, search, and the count in the header, covers all of them. The filter **All / Code / Wiki** (`?repo=code` or `?repo=wiki`) narrows the list, the counts, and the authors. It shows only when the project has a subproject. "Ready to merge" evaluates each proposal with the gates of its own repository, so a wiki proposal never waits for checks.
- "Ready to propose" lists the pushed bookmarks of the parent only, and is hidden under the filter Wiki. A bookmark of the wiki is proposed with `shl pr -b`.
- `subprojects::locate` finds the repository of proposal `#N`. The page has the parent's URL, asks for that path first (`locate_proposal`), and passes it to every other RPC and form. `proposalHref` in `src/lib/project-route.ts` builds these URLs from either path.
- REST and `shl pr` work on one repository, that of the path or the remote. For a proposal that another repository of the family has, the `404 proposal_not_found` names it: `proposal #7 is in nea/shelter+wiki, not in nea/shelter`. Who can't read the project gets `project_not_found`, as for a missing one.
- A change in a subproject also touches the live stamp of the parent, and so does creating, moving, or deleting the subproject, so an open page of the parent refreshes.
- A docs change that goes with a code change is a second proposal that depends on the first. See [linked-proposals.md](linked-proposals.md).

### Pages of a subproject

`subprojects::page_redirect` decides what a page under `/{owner}/{project}+wiki` does. It looks at the path only, so it doesn't tell whether the wiki exists.

| Page | Result |
| --- | --- |
| `/code`, `/changes`, `/compare` | The wiki's own, under the parent's header, with a line that names the wiki |
| `/` | The parent's Wiki tab |
| `/proposals`, `/proposals/new` | The parent's list with the filter Wiki |
| `/proposals/N`, `/issues`, `/releases`, `/settings`, `/wiki`, and below | The same page of the parent |
| `/flake` and below | The parent's Flake page, without the revision, which is one of the wiki |

Git, `shl`, and REST addresses of a subproject don't redirect. On the wiki's own pages and on the Wiki tab, the parent's header marks the Wiki tab, and its Clone button has the address of the wiki.

### Merge rules

Subprojects use the parent's merge role, approval, signature, and conflict rules, and its rule for direct pushes to trunk, with two differences:

- **Pinned bookmarks are protected.** Otherwise any signed-in user could change published docs without review. A bookmark that a release pins takes the same direct pushes as trunk: from project admins, if the project allows it, with the parent's signature and conflict rules ([proposals.md](proposals.md), D1). Proposals to it merge with the usual gates. Nobody can delete it, neither with a push nor with a merge (`409 bookmark_pinned`). A merge that lands a pinned bookmark somewhere else leaves the bookmark where it is, and one that lands only a part of it is refused if it would rewrite the rest. The same holds for the default bookmark of every project (`409 bookmark_in_use`), so merging the wiki's trunk into a release's bookmark never rewrites trunk. The protection starts with the first pin and ends when the last one is dropped. Other bookmarks stay open to every user who can read the project.
- **A wiki doesn't require checks.** It may have no flake, so the parent's required checks could never pass. The server queues no sandbox job for a wiki, neither for its trunk and proposals nor for its Flake page, and nobody can start one.

## Wiki

The code is `src/server/wiki.rs` (`$/wiki`), `src/server/wiki_edit.rs` (`$/wiki_edit`), `src/server/wiki_search.rs` (`$/wiki_search`), `src/server/repo/pages.rs`, `src/server/repo/page_text.rs`, and `src/components/wiki/`.

### Setting up

Everyone sees the Wiki tab once the project has a wiki. Before that only maintainers see it, with the button "Set up wiki".

- Setting up creates the wiki with the trunk bookmark `main` and one commit, which adds a home page (`README.md`) that says how pages work. Shelter signs the commit for the maintainer, like the first commit of a project. Trunk rules don't stop it: a maintainer who isn't a project admin can set up a wiki too, but only its first commit, and only onto a trunk that doesn't exist yet.
- It does only what is missing. After a failure, the tab says that the wiki has no pages and offers "Add the first page", which finishes the job. Of two maintainers who set it up at once, both succeed, and there is one page.
- With a signing key that was replaced, the server refuses before it creates anything.
- A project that needs the signature of a user on each change gets a wiki without a page, and the tab shows the commands for the first push.

### Reading

The address of a page is `/{owner}/{project}/wiki/{version}/{page}`. `/wiki` is the home page of `latest`. Changing the version keeps the page.

`Wiki::version` says what a version means, in this order:

| Version | Shows |
| --- | --- |
| `latest` | The version that the newest release pins. Trunk when there is no release, or when that release has no wiki version; the page says which of them it is |
| `trunk` | The wiki's trunk bookmark, whatever its name |
| A release tag | The version that the release pins |
| A change ID or commit ID, or a unique prefix | That commit |

- A release with the tag `latest` or `trunk` is at `tag:latest` or `tag:trunk`. A tag with a `/` has it as `%2F`.
- Bookmarks and revsets are no versions. Anyone can push a bookmark, and its name could look like a release.
- A version that can't be read is never replaced with another one. The page says why: nothing has the name, the ID is ambiguous, the release has no wiki version, or its bookmark has conflicts or is gone.
- A version outside the history of the wiki's trunk has a warning that nobody may have reviewed it, with a link that compares it with trunk.

**Pages.** `repo/pages.rs` has the one rule for addresses, the page tree, and links between pages:

- Each file that ends in `.md` is a page. Its address is its path without `.md`. The address of a `README.md` is its folder.
- When two things would have one address, the page has the longer one. With `a/b.md` and `a/b/README.md`, the second is at `a/b/README`.
- Browsers drop the names `.` and `..` from a URL, so no address has them. The files `..md` and `...md` are at `..md` and `...md`, and a link to such a page that is missing leads there too.
- Names must match exactly, also in upper and lower case. Only `README.md` may be spelled in another case.
- Symlinks aren't followed.
- The page tree lists at most 2,000 pages. The others still open from links.

The tree, the page, and its links are read at one commit. `wiki_page` returns the first two, and `wiki_links` resolves the links and images of the page, at most 1,000 in one call. Images are shown from the same commit. A link to another file of the wiki opens it in the wiki's code page, and a broken link is marked as one.

The page says so when its file has conflicts (with the conflict), isn't text, or is over 1 MiB. A page that the version doesn't have names the versions that have it, out of trunk and the newest 20 releases.

**Text that takes too long to render.** Some texts would keep the server busy for minutes, such as 300 KB of `[a](`. They show as plain text, with a line that says so. This holds for all Markdown on the site: wiki pages, READMEs, issues, proposals, comments, release notes, and the preview of the editor. What counts is the work that a text makes, not its size: a page of 1 MiB of ordinary Markdown shows in full. The limits are in `src/lib/markdown.ts`: 100 levels of nesting, 100,000 parts that show, and a budget of parser steps that grows with the length. What a page has beyond its text, such as the address of a definition that many links name, is limited to 100,000 characters and ten times the text (`src/components/markdown.tsx`); links and images beyond that show their source. No limit is a time, so the server and the browser always agree. In the text field of the editor, only the paragraph that takes too long loses its highlighting. The search still finds the headings of such a page, but opens it at the top.

**Markdown.** All Markdown on the site is CommonMark with GitHub's tables, task lists, `~~strikethrough~~` and bare addresses. On purpose it differs in this: HTML shows as text, and comments not at all; a link to another scheme than `http`, `https` and `mailto` shows only its text; `www.` addresses lead to `https`; headings below level 4 look like level 4; footnotes and `> [!NOTE]` show as they are written.

An open page refreshes after a push to the wiki, a merge, a new release, and a change of a release's wiki version. REST has no pages of its own: read the files of `owner/name+wiki`.

### Search

The sidebar of the wiki has a search field. Its results take the place of the page while the reader types, and clearing the field returns to the page, at the same place. Every navigation closes them, also one to the same page, and so does the editor. A result has the title, the heading that the match is under, the address, and a piece of the text, with the matches marked. It leads to that heading, in the same version. After opening a result, Enter in the field shows the results again.

The search covers the version being read, at the commit that the version has when the reader types: titles, addresses, headings, and the text that the page shows. Markup, URLs, comments, and link definitions aren't searched.

**Matching.** A page needs every word of the search.

- A word matches the start of a word, so results come while it is typed. Letters after a `_`, `/` or `-` start a word too, and so do digits after letters: `page` finds `wiki_page`, and `0.4` finds `v0.4.2`. A word that starts with a symbol, such as `--draft`, matches as it is written. So does Chinese, Japanese, or Thai, anywhere in the text.
- Upper and lower case, accents, and the different ways to write a character in Unicode don't matter: `resume` finds "Résumé".
- A word in the title counts more than one in a heading or the address, and that more than one in the text. Then pages with the words in a row, as in the search, come first. Pages that match equally well are in the order of their files.

**Pages found by name only.** A page that has a conflict, isn't text, or is over 1 MiB is found by its address and the title that comes from it. The results say how many there are.

**Limits.** A search covers the 2,000 pages that the page tree lists, reads at most 16 MiB of them, starting near the root, and starts to read no page after 5 seconds. A page that takes longer than 3 seconds to parse is found by name only. When a limit cut it short, the results say how many pages were searched. The pages beyond the size or the time are found by name. After the time ran out, "Search more pages" goes on from there. A search has at most 128 characters and shows the best 30 pages.

**Kept texts.** There is no index. The first search at a commit reads its pages, and the server keeps their text in memory, for each project and commit, up to 128 MiB for all projects. Searches of one commit at the same time wait for one reading. At a new commit, only the files that changed are read. A wiki of 500 pages is fast enough this way: the first search reads it in well under a second.

**Command palette.** The palette of a project lists up to five wiki pages below its other rows, with the version in the heading: the version being read in the wiki, and the latest one on other pages. They have a request of their own, so the other rows don't wait for them.

Search has no REST or CLI command.

### Editing on the web

The editor of a page is at its address with `?edit`. **Edit page** opens it. A page that doesn't exist yet starts there too, from **Add page**, from a broken link, or from a missing page. The rule for addresses decides its file: `guides/setup` is `guides/setup.md`, and the folder `guides` gets `guides/README.md`.

An edit goes to the bookmark that the version follows: trunk, or the bookmark that a release pins. A version that is a fixed change is read-only, and its editor offers to edit trunk instead.

| Way to save | Who | Result |
| --- | --- | --- |
| **Propose it** | Everyone who can read the project, as with `shl pr` | A new anonymous proposal to the bookmark |
| **Add it to your proposal #N** | The author of an open proposal to the same bookmark (any other is `409 other_bookmark`), so that an edit of several pages stays together | A new change on top of the proposal. It belongs to the last merge group and has no approval |
| **Commit it to `<bookmark>`** | Project admins, if the project allows direct pushes to trunk | The bookmark moves, with the signature and conflict rules of a push |

Each edit is one change of one file. The user is its author and committer, and Shelter signs it with its own key. Its description is what the user wrote, or `Edit <file>` or `Add <file>`. An edit that changes nothing makes no commit (`409 no_changes`).

A project that needs the signature of a user on each change shows the CLI steps instead of the editor. If the setting changes while an editor is open, the steps take its place, with a button that copies the unsaved text.

**Edits that meet.** The save names the commit that the editor opened. When the bookmark or the proposal has moved since, only the edited file counts:

- Only other files changed: the edit goes on top of the new version.
- The file changed: `409 stale_state`, and nothing is written. The editor keeps the text, shows the other version beside it, and offers to propose the edit instead. A refresh of the page tells of the other version before the user saves.
- A new proposal goes on top of the commit that the editor opened, so its reviewers see the conflict. It is refused only if that commit is no longer in the bookmark's history.

**Failures and retries.** The server finishes a save whose request was dropped. A failure leaves either everything or nothing. The editor gives each edit a key. The change ID follows from the key, the user, the file, and the place that it is saved to, so a second try finds the first one and doesn't save the edit twice. This also holds after its proposal was merged or closed: the answer names that proposal. The bookmark that is trunk, or that a release pins, when the edit is written has the rules of one, also if that changed during the save.

**What can be edited.** A Markdown file that is text, has no conflicts, and is at most 1 MiB. It keeps its kind of line endings and its final newline. A new file and its new folders must have names that work in a URL and in every checkout. `src/server/repo/names.rs` has the rules and where each comes from: no spelling of `.git` or `.jj`, no device name, character, or ending that Windows doesn't have, no `\` or `%2F`, no `..md` or `...md`, and no name that differs from one that is there only in case or in its Unicode form. Files that were pushed with such a name can still be edited. Renaming and deleting pages and uploading images need a clone.

**The editor** has Write and Preview, and Side by side on wide screens. The preview uses the renderer of the page and checks the links at the commit that the editor opened. A preview that fails says so and leaves the text alone. The editor asks before unsaved text is lost, for links, Back and Forward, the command palette, a reload, a closed tab, and signing out.

**Unsaved text.** The tab keeps the text of an edit until it is saved or given up (`src/lib/drafts.ts`).

- After a reload, a crash of the page, or a session that ended, the editor offers the text: continue with it, copy it, or discard it. It is never put in unasked. Other pages name the edit and link to its editor, also when its project can't be read any more.
- If the project is deleted, moved, or made private while an editor is open, the editor stays, says so, and offers to copy the text.
- What is typed while a save runs stays in the editor, as the next edit on top of the saved one.
- An edit whose page changed since is compared like any other (see above). Two tabs on one page have a draft each.
- The text is in `sessionStorage`, so it goes with the tab, which asks before it closes. `localStorage` would survive that, but it would leave the text of private projects on a shared computer after a session that ran out.
- A draft is only shown to the user who wrote it. When someone else signs in, it is deleted.
- Signing out asks if any tab of the browser has unsaved text, and then deletes it in all of them. An editor that is still open in another tab then says that its text isn't kept. It keeps it again when signing out failed, or when the same user signs in again.
- If the storage is full or blocked, the editor says that the text isn't kept.

The code that saves is `proposals/file_edit.rs`, with `server_commit.rs` and `repo/edit.rs`. It knows nothing of wikis, so other edits of one file can use it.

### Editing locally

```sh
shl clone nea/shelter+wiki
shl pr                 # propose to the wiki's trunk
shl pr --to v0.4.2     # propose to an older release's docs
```

The default destination is `shelter-wiki`. It is a separate checkout: cloning the parent doesn't download the wiki, and `shl clone` names the command that does.

## Figma changes

The [wireframe](https://www.figma.com/design/kvt8GNnser5LBXjxyDZHOH/Shelter?node-id=131-773) predates this design and keeps the wiki in `docs/wiki/`.

- File paths lose the `docs/wiki/` prefix, and the note about `docs/wiki/` goes.
- "Commit straight to trunk" names the bookmark being edited.
- The New release page gains the wiki version field, and a release shows its version (both implemented).
- The proposal list gains the tag and the filter.

## Open questions

1. Which kinds come after the wiki, and can users define their own? Each kind chooses its page, whether publishing creates a bookmark, and whether checks are required. The table of pins has room for them, but the `wiki` field of a release names only the wiki.
2. Should a docs fix for an old release offer to propose the same change to trunk?
