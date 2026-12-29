# Project Visibility, Anonymous Access, and Page Caching

Status: the column, the read check, and the filtered lists are implemented (`src/server/access.rs`). Linked proposals hide unreadable projects ([linked-proposals.md](linked-proposals.md#private-projects)). Project admins change the level in the Danger zone of the project settings (`settings::change_project_visibility`), which offers all three. V2 is implemented too: visitors without an account read public projects over the protocol, Git, and REST, and on every page that [Crawlers](#crawlers) leaves open. V3 and V4 are implemented ([Page caching](#page-caching)).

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
| Page and browser RPCs | `reads.rs`, `compare.rs`, `issues.rs`, `releases.rs`, `wiki.rs`, `wiki_edit.rs`, `wiki_search.rs`, `settings_wiki.rs`, `proposals/rpc.rs`, `ci.rs`, `ci_evaluations.rs`, `ci_cache.rs`, `live.rs`, `work_item_search.rs`, `projects::project_header` |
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

`src/server/page_cache.rs` keeps the rendered pages of visitors without an account in memory: the home page, and the pages of public projects, both as HTML and as the output for a navigation. A visitor's page holds nothing of its reader, so every visitor may get the same one. A request with an `Authorization` header skips the cache, and so does one of a user, except for a shared document. A user is who has a live session (`auth::has_user`): a forged, ended, or banned one gets what a visitor gets, in every limit too. That is one lookup by key for each such page, and nothing of it is kept.

### Shared documents

These pages of a public project are one document for visitors and users, so that a CDN can answer users too (user decision): Overview, Code, Releases, the wiki, the page of one change, the list and the page of issues, and the list, Conversation, Files, and Changes of proposals. `page_cache::shared` lists them. So these are all the pages of a project that a visitor has.

- The server renders one as for a visitor, and removes the cookies from the request first. So the render can't know its reader, and nothing personal can get into the page by mistake. If that render fails, or a visitor may not name the revision, a user gets a page of their own at once.
- A browser that is signed in shows the document, and then loads its own version of the page, which React puts in its place (`useOwnPage` in `src/components/shell/own-page.ts`). That brings the account menu, the rail and file tree of Code, and what a maintainer has. It also corrects a document that a CDN kept from before a push.
- Only documents are shared. The request for a navigation (`treat-build`) always renders for its user, so clicks between pages show no outlines. For a visitor it comes from the cache, but not from a CDN.
- The own page has to have the same elements at the same places as the shared one, or React builds the content again, and the scroll position and a selection in it are lost.
- The runtime loads the document again when it can't refresh. With a shared document, that would never end. So `refreshInPlace` (`prefetch.ts`) fetches the output first, and `useOwnPage` doesn't try the same document twice in 10 seconds. Never call `refresh` for this directly.
- The cookie `shelter-account` only says that this browser signed in. The server sets and clears it with the session (`page_cache::hint_account`), and the browser corrects it. The document reads it before the first paint, so a user never sees "Sign in" flash.
- What is the same for every user, such as a link to a page that needs an account, is in the document, and shows at once in a browser that is signed in (`WithAccount`, `NavItem.account`, the CSS variant `account:`). What depends on who it is has an outline of its size.
- A form that is the same for every user, such as a reply, is in the document too and works at once. `WithAccount` keeps it at its place when the own page loads, so what someone typed stays. In an event handler, `hasAccount` tells a waiting user from a visitor.
- The "Viewed" marks of a proposal arrive with the own page. They fold their files then, but not one that the reader has scrolled to (`beingRead` in `diff-view.tsx`).
- Never put data that only some may see into a shared document, not even hidden. Pending comments, the choices of the pickers of an issue, and the bookmarks that are ready to propose come with the own page.
- The pages of a project that isn't public render for each user.

Treat's own page cache (DR-60) isn't used. It refuses a render that calls a function that reads the request, which nearly all of ours do.

### How the cache works

- It is an application layer, not route middleware: the mark of a failed read (below) reaches the reads of a render only from there.
- **Access:** each request reads the project's row and checks that it is public, before the cache. A project that becomes private is closed at once.
- **Changes:** a page belongs to one state of its project: its row, whose operation number each push raises, and its live stamp, which `Live::touch` moves. The home page belongs to the rows of the public projects. Anything else that a page shows, such as a user's name or the result of a check, is up to 60 seconds old. A new kind of change that visitors should see at once has to touch the stamp.
- **Not stored:** a read whose answer depends on the moment, or on who asks, calls `Visitor::fail_page` first. Then nobody else gets the page, and a user gets one of their own.
- **Room:** the render of a visitor's page needs a permit (`Limits::visitor_renders`, half of Treat's render slots), also when the page isn't kept; the sign-in and device pages have four of their own (`Limits::visitor_sign_ins`), so that crawlers don't keep users out. Without one, a visitor gets the page from before or a `503`. A user never waits for them. A shared document that renders for a user takes none of the visitors' room, neither for its render nor for its reads (`Visitor::is_limited`). If a visitor's render of it runs already, or a read of it fails, the user's own page renders at once.
- **Failures:** pages show a failed read inside a `200`, so the status doesn't tell. A read that a visitor's limit refuses marks the page (`Visitor::fail_page`), and any other server error of a Treat call that ends meanwhile counts too (`error::server_errors`). Such a page isn't kept. The one from before stays, if the project hasn't changed.
- One request at a time renders a page. Others wait, or get the page that has just become too old. If that render gives no page to keep, those who waited each render their own. A user waits only for the render of another user.
- The pages take up to 64 MiB together, and one of more than 4 MiB isn't kept.

### Shared caches

- A shared document carries `Cache-Control: public, max-age=0, s-maxage=60`, and an `Age` that counts from its render. So a CDN and Shelter together show it for 60 seconds at most. Every other page stays `private, no-store`, also a visitor's from the cache. So a CDN needs no rule about sessions.
- A CDN can keep a page for that minute after its project becomes private. Don't add `stale-while-revalidate`, which lengthens that time.
- What never changes (objects, clones, NARs, release files, raw files at a commit) is `private` for a user, and `public` with `s-maxage=60` for a visitor (`visitors::hold`), as its project is public then. A browser keeps it for a year.
- Every other answer under `/api/` and of Git says `private` (`api::keep_private`): some CDNs store an answer without a `Cache-Control`, also one to a request with credentials. A new route needs nothing for that.

## Crawlers

The first visit to each URL misses the cache, so caching protects only as far as the URLs open to visitors without an account are few. These rules hold for pages, RPCs, REST, and the protocol alike:

| Read | Without an account |
| --- | --- |
| The home page, with the public projects; Overview, releases | Yes; a search of the releases needs an account |
| Lists of issues and proposals by state, order, and one label; each issue | Yes; a search or another filter needs an account |
| A proposal: its conversation, and the diffs of the commits it names | Yes; Evolution and Checks need an account |
| The wiki at the trunk and at releases | Yes; at any other commit it needs an account |
| Files at the trunk, a bookmark, or a tag | Yes |
| The diff of one commit against its parents | Yes: one page per commit, which never changes |
| A file or directory at any other public commit | Yes, but nothing beside it, so that permalinks work |
| The log beside a file or directory, file history, custom revsets, Compare, search | No: slow, or endless combinations |
| Flake evaluation | No: it starts a VM |
| The operation log (`ops`) | No: it names commits that were removed |

- The Code page of a visitor shows the file or directory without the Changes rail and the file's sidebar. The file at a commit never changes, but what stands beside it does.
- A visitor can open every public commit of a public project: its diff, its directories, and its files. Public is what the bookmarks, tags, and proposal refs reach now, the published releases with their wiki versions, and the latest revision and the landed commits of each proposal, drafts included (user decision). What was moved away from is not, such as a secret that a force push replaced: `visitors::first_hidden` decides that by the commit, so it holds for every spelling (`<change>/1`, an ID, a prefix of one), and the answer is that for a revision that doesn't exist. Every entry point that takes a revision or a commit from a visitor has to ask (`page_read_at`, `check_reads`, `check_commit`). Trees and files by their object ID need an account, since finding out who has them would take a walk of all commits. Users can still open any commit by its ID until a prune.
- Reading a project isn't enough for what its CI shows: a log can quote a private input. `ci_shelter_pins::may_see_ci_output` decides that per commit ([Trust](combined-checks.md#trust)); everyone who reads the project sees the status.
- `visitors::check_rev` decides how a visitor may name a revision: the trunk, or one bookmark, tag, change, or commit by its name, and no other revset. `rest::check_visitor` lists the REST resources open to them. Badges are open too, and say "unknown" for what a visitor may not know ([Badges](flake-page.md#badges)). The project layout sends a visitor to sign in, and back, for the pages that aren't in its `OPEN_ROUTES`.
- Visitors have limits of their own (the table in `src/server/visitors.rs`), so a crawler slows down only other visitors: renders, reads (in all and for each project, below the limits of jj jobs), transfers, and request bodies. When one is full, the answer is `503` with `Retry-After`, and the page offers to sign in; Git gets a `401`. A request checks access first, then reads its body, and only then takes a permit, so neither a private project nor an unsent body takes one; that holds for forms, browser calls, and the device sign-in of `shl` too (`visitors::read_form`), whose first 64 KiB take no room of the bodies, so that signing in works when others use it up. A page renders to its end before anyone reads it, so a slow client keeps no render. From there, a page or the answer of a call of more than 64 KiB takes its bytes from the room of those that wait to be read (`visitors::hold_page`), also from the cache. The GitHub callback takes no permit: it renders nothing, and waits for GitHub. A response gives its permit back when its client takes nothing for two minutes. Its pieces are counted until the connection has sent them, so a layer that reads the body of a large one must drop each piece (`api::read_all`), and hold what it answers instead (`visitors::Room`).
- A new read of a page runs in `visitors::within` its permit. That marks the read as a visitor's (`visitors::reading`), so that it leaves room to users where both share something: visitors get at most two of the three permits for large merges and diffs, one in each project, and half of the memory for the objects that jj writes. A user who asks for a memoized read that a visitor runs doesn't wait for it, but runs it too.
- Files at any commit are every file times every commit, the one endless set that stays open. If crawlers get through the limit, this read is the first to need an account.
- Visitors open the diff of any commit, so what one diff may cost is bounded ([limits of merges](../docs/operations.md#limits-of-merges)). Past the limits the page says that it is too complex.
- Wiki pages are open to visitors like other pages. Wiki search and archives of a revision need an account, as each can read many files.
- The pages of visitors don't refresh by themselves (`LiveRefresh`), as each would hold a connection.
- The browser keeps unsaved text by the ID of its author (`src/lib/drafts.ts`). A signed-out page neither shows nor deletes it, and an action that needs an account leads through the sign-in page and back.
- Clones aren't pages, so no page cache helps them. The reverse proxy limits the rate per address, as `docs/operations.md` describes.

## Order

- **V1: Visibility.** The column, the read check, every entry point and list above, and the setting. Everyone still signed in then.
  **Done when** a test calls each entry point as an outsider, a contributor with a pending invite, and an accepted contributor of a private project, and compares the outsider's answer with that of a missing project. Tests also cover each list, a hidden linked proposal, a rebuilt row, and a subproject.
  A reader who loses access also loses what is already open. The CI log stream (`ci::follow`) checks access before each event. A change of the level touches the live stamps of the project and of linked ones. Open issue, proposal, and wiki pages (`LiveRefresh`) then fetch the stamp again, and its `404` ends the subscription and loads the not-found page. An editor of a wiki page with unsaved text stays open instead and says that the project can't be read. The other pages have no stamp: they keep what they show until the next navigation, which fails. Removing a collaborator or changing their role touches the same stamps.
  Project admins manage collaborators in the project settings (`src/server/collaborators.rs`): they invite a user of this server with a role, and the invite gives no access before that user accepts it on their home page, which names the project even when it is private. A collaborator of any role can leave (`leave_project`), but not the owner. Whoever leaves or is removed is unassigned, in the same transaction, from the open issues of the project and its subprojects, unless they still have a role as the owner or a server admin (`issues::unassign_outsider`); closed issues keep their assignees. `shl project collaborators` and `shl project invites` do the same through the REST API (`…/collaborators`, `/api/v1/user/project-invites`), which calls the functions behind the RPCs. A subproject has no list of its own.
- **V2: Anonymous access.** Public becomes available. A signed-out shell, public pages, and `git clone` and `shl clone` without a token.
  **Done when** the entry point tests also run without credentials, and the signed-out pages are checked in the browser.
- **V3: Page cache.** For the pages of visitors, and the shared documents for everyone.
  **Done when** tests show a hit for a second visitor, a new render after a change, that a signed-in user neither gets nor fills one that isn't shared, that a shared render gets no cookies, and a refusal right after a project becomes private.
- **V4: Shared cache headers.**

V1 comes after S3 of [wiki-and-links-plan.md](wiki-and-links-plan.md) and before S4 and R1, which change `issues.rs`, the compare pages, and `releases.rs`.
