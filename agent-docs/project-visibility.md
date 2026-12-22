# Project Visibility, Anonymous Access, and Page Caching

Status: the column, the read check, and the filtered lists are implemented (`src/server/access.rs`). Linked proposals hide unreadable projects ([linked-proposals.md](linked-proposals.md#private-projects)). Project admins change the level in the Danger zone of the project settings (`settings::change_project_visibility`), which offers `members` and `private`. V2 is implemented too: visitors without an account read public projects over the protocol, Git, and REST, and on every page that [Crawlers](#crawlers) leaves open. The setting still refuses `public`, for the reasons there. Still design: V3 and V4.

## Levels

`projects.visibility` (`ProjectVisibility`):

| Level | Who can read |
| --- | --- |
| `public` | Everyone, also without an account (from V2) |
| `members` | Every signed-in user |
| `private` | Server admins, the owner, and collaborators of any role whose invite is accepted |

- Existing projects and new ones are `members`, so an upgrade changes nobody's access.
- A row that `projects::reconcile` rebuilds from storage is `private`, because storage doesn't know the visibility. `from_info` therefore gives `private`, and the code that creates a project sets the level.
- Only a project admin can change the level.
- A subproject has its parent's visibility. The check follows `parent_id` and ignores the subproject's own column, which no form or API sets, so the two can't differ.

## The check

`access::readable_sql` is the one rule, an SQL condition. Every entry point that takes a project path checks it (`access::project_path`, `readable`, or `project`) before it reads or writes anything, because writing needs reading too: any signed-in user may open an issue or a proposal in a project they can read, or push a bookmark other than the default one.

A caller who can't read a project gets the same answer as for a project that doesn't exist: `404 project_not_found`. From V2 on, a caller without credentials gets `401` from Git, the protocol, and REST, and the sign-in page on the web, for private and missing projects alike.

Creating a project at a taken path, or moving one there, still fails with `project_exists`, because paths are unique. That confirms a guessed path of a private project to the few who may write there: a user whose name is the owner segment, also when the project has no owner or another one, and the owner of another project under that segment. Only a project's owner or a server admin may rename or move it (`projects::can_move`), so its collaborators can't guess paths that way.

### Entry points

| Surface | Code |
| --- | --- |
| Page and browser RPCs | `reads.rs`, `compare.rs`, `issues.rs`, `releases.rs`, `wiki.rs`, `wiki_edit.rs`, `wiki_search.rs`, `settings_wiki.rs`, `proposals/rpc.rs`, `ci.rs`, `ci_automation.rs`, `live.rs`, `work_item_search.rs`, `projects::project_header` |
| REST, with release downloads and the Nix cache | `rest.rs` (`project_get` and `write`) |
| Protocol | `api.rs`: every endpoint, and the project list |
| Git Smart HTTP | `git_http::serve` |
| CI log events | `src/routes/api/ci/events/get.rs` |

### Reads across projects

These show data of projects that the page isn't about, so they filter by the same rule in their query (`access::readable_by` or `readable_sql`) rather than checking each row:

- `all_projects`, which the site shell, the home page, and the command palette use, and the protocol's project list
- profiles: maintained projects, authored proposals, and recent activity
- the personal lists of proposals and issues, and the counts in `shell_viewer`
- linked proposals, in each of these places:
  - `links::list`, which the card, REST, and `shl pr view` use
  - `MergeGates.dependencies.unmerged`, and the message of `409 not_mergeable` in `merge.rs`
  - the payloads of the `link_added` and `link_removed` events on the timeline
  - the plan of a set to merge (L4)

The lists that cover a project and its subprojects (`service::list`, `web_index::index`, the counts of `project_header`, the palette, and `subprojects::locate`) check the project alone, because its subprojects are readable by the same users.

The live stamp of a project counts its own touches only, so it doesn't show activity in others.

A link to an unreadable proposal shows only "a proposal in a private project", without its path, number, title, or state, and one from it isn't shown. A dependency on one still blocks the merge. Two things stay visible: when a hidden dependency has merged, as the gate opens then, and that something linked changed, as the live stamp moves.

Adding a link needs read access to both projects. `Reference::find` answers the same `404` for an unreadable project, a missing project, and a missing proposal in an unreadable project, and it runs before the checks behind `link_cycle` and `link_exists`, which would confirm that a proposal exists.

## Page caching

Treat's page cache (DR-60) serves one render to many requests, and refuses a render that calls a function that reads the request. So project pages render **without knowing the viewer**.

- **Access:** the route middleware of `[owner]/[project]` checks read access on every request. It runs outside the page cache, so also on hits, and a project that becomes private is closed at once. The cached render may then belong to a private project, since nobody gets it without passing the middleware.
- **Render functions:** they take no `Extract<…>`. They must not be `#[treat::rpc(browser)]`, because a browser call skips the page's middleware. A function that browsers call keeps its own check.
- **Viewer data** loads in the browser after hydration: the account menu, `can_maintain`, votes, viewed files, reviewed changes, and draft releases. Drafts never enter a cached render.
- **Invalidation:** one tag per project path. `Live::touch` covers changes to proposals and issues. Pushes, settings, releases, CI results, moves, and deletions need to invalidate too.
- **Expiry:** changing the visibility, moving, and deleting use `Cache::expire`, not `invalidate`, which would serve the old page once more.

### Shared caches

- Responses for public projects carry `Cache-Control: public, max-age=0, s-maxage=60`. All others stay `private, no-store`.
- The middleware sets the header from the visibility it just checked.
- A CDN can keep a page for that minute after its project becomes private. Don't add `stale-while-revalidate`, which lengthens that time.
- Immutable objects, clones, and NARs are `private` today. For public projects they can become `public`, but their year-long `max-age` would outlive a change to private. They get a shorter `s-maxage`, or the CDN is purged on the change.

## Crawlers

The first visit to each URL misses the cache, so caching protects only as far as the URLs open to visitors without an account are few. These rules hold for pages, RPCs, REST, and the protocol alike:

| Read | Without an account |
| --- | --- |
| The home page, with the public projects; Overview, releases | Yes |
| Lists of issues and proposals by state, order, and one label; each issue | Yes; a search or another filter needs an account |
| A proposal: its conversation, and the diffs of the commits it names | Yes; Evolution and Checks need an account |
| The wiki at the trunk and at releases | Yes; at any other commit it needs an account |
| Files at the trunk, a bookmark, or a tag | Yes |
| The diff of one commit against its parents | Yes: one page per commit, which never changes |
| A file at any other commit | The plain file only, so that permalinks work |
| The log beside a file or directory, file history, custom revsets, Compare, search | No: slow, or endless combinations |
| Flake evaluation | No: it starts a VM |

- The Code page of a visitor shows the file or directory without the Changes rail and the file's sidebar. The file at a commit never changes, but what stands beside it does.
- `visitors::check_rev` decides which revisions a visitor may name: the trunk, or one bookmark, tag, change, or commit by its name, and no other revset. `rest::check_visitor` lists the REST resources open to them. The project layout sends a visitor to sign in, and back, for the pages that aren't in its `OPEN_ROUTES`.
- Reads for visitors run under limits of their own (`visitor_reads` for pages, `visitor_transfers` for the protocol, Git, and REST), so a crawler slows down only other visitors. When it is full, the answer is `503` with `Retry-After`, and the page offers to sign in.
- Files at any commit are every file times every commit, the one endless set that stays open. If crawlers get through the limit, this read is the first to need an account.
- The setting doesn't offer `public` while cancelled page loads can block the server's other pages for seconds: today that takes an account, and then it wouldn't.
- Nor while the diff of one commit can outlast its deadline: a merge with 10,000 parents takes about 8 s of CPU, and visitors open the diff of any commit.
- Wiki pages are open to visitors like other pages. Wiki search and archives of a revision need an account, as each can read many files.
- The pages of visitors don't refresh by themselves (`LiveRefresh`), as each would hold a connection.
- The browser keeps unsaved text by the ID of its author (`src/lib/drafts.ts`). A signed-out page neither shows nor deletes it, and an action that needs an account leads through the sign-in page and back.
- Clones aren't pages, so no page cache helps them. The reverse proxy limits the rate per address, as `docs/operations.md` describes.

## Order

- **V1: Visibility.** The column, the read check, every entry point and list above, and the setting. Everyone still signs in, so the form offers only Members and Private until V2.
  **Done when** a test calls each entry point as an outsider, a contributor with a pending invite, and an accepted contributor of a private project, and compares the outsider's answer with that of a missing project. Tests also cover each list, a hidden linked proposal, a rebuilt row, and a subproject.
  A reader who loses access also loses what is already open. The CI log stream (`ci::follow`) checks access before each event. A change of the level touches the live stamps of the project and of linked ones. Open issue, proposal, and wiki pages (`LiveRefresh`) then fetch the stamp again, and its `404` ends the subscription and loads the not-found page. An editor of a wiki page with unsaved text stays open instead and says that the project can't be read. The other pages have no stamp: they keep what they show until the next navigation, which fails. Removing a collaborator or changing their role touches the same stamps.
  Project admins manage collaborators in the project settings (`src/server/collaborators.rs`): they invite a user of this server with a role, and the invite gives no access before that user accepts it on their home page, which names the project even when it is private. A subproject has no list of its own.
- **V2: Anonymous access.** Public becomes available. A signed-out shell, public pages, and `git clone` and `shl clone` without a token.
  **Done when** the entry point tests also run without credentials, and the signed-out pages are checked in the browser.
- **V3: Page cache.** Overview, Code, and Releases first, then issues and proposals.
  **Done when** tests show a hit for a second viewer, a new render after each kind of change, no viewer data or drafts in the cached output, and a refusal right after a project becomes private.
- **V4: Shared cache headers.**

V1 comes after S3 of [wiki-and-links-plan.md](wiki-and-links-plan.md) and before S4 and R1, which change `issues.rs`, the compare pages, and `releases.rs`.
