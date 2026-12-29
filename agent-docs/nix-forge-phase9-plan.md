# Shelter Phase 9 plan: hosted sites and apps, more Nix help

Date: 2026-12-28. Status: 9A is being built. 9B and 9C are outlines. 9D is on hold.

## Decided

| Topic | Decision |
| --- | --- |
| Domains | One for previews, one for production, and custom domains on top. All of it is configuration, also Shelter's own origin. Domains of their own are the recommendation, such as `example.net` and `example.org` next to `shelter.example.com`. One domain is enough: `previews.example.com` and `sites.example.com` work, with [weaker isolation](#one-domain-for-everything). |
| Self-hosting | Any reverse proxy works, and any DNS provider with an API that an ACME client knows. With another one, a CNAME from `_acme-challenge` to a provider that has one is enough. Shelter speaks plain HTTP and needs only [what a proxy has to do](#what-the-proxy-has-to-do). |
| Certificates | One wildcard certificate for each hosting domain, by DNS challenge. Custom domains have certificates of their own, set up by hand or on demand. |
| Addresses | A host belongs to an **environment** (production, or the preview of one proposal). The environment points to its active deployment. |
| Who decides what | The repository says what the site is (`shelter.toml`). The project's settings say whether it is hosted, who can open it, and under which domain. |
| Custom domains | Only server admins set them. Letting maintainers do it needs a proof by DNS record and a DNS client. |
| Private projects | Previews need a Shelter sign-in. Production has a switch "Everyone". |
| Public projects | Everyone may open their previews, also without an account: the commits are public, and those of outsiders wait for a maintainer. |
| Commits of outsiders | A commit that no collaborator pushed needs a maintainer's click. It counts for that commit only. |
| Data and secrets (9B) | `/data` for production only, if switched on. Previews start empty and get only secrets marked for previews. |
| Starts of apps (9B) | Cold or half-cold. No snapshots of running apps, so no secrets on disk. |
| Old data | None. No upgrade code. |

In the code, "deploy" already means effects (`project_deploy_settings`, job kind `deploy`, "Deploy & effects"). So the new names are **site** and **environment**, and the settings section is **Hosting**.

## Order

| Part | Gives |
| --- | --- |
| 9A | Static sites: production, previews, custom domains |
| 9B | Apps in microVMs that sleep when nobody uses them |
| 9C | Four separate improvements for Nix projects |

---

# 9A: static sites

## How it works

1. CI builds the package `site` of the flake, like any other package.
2. If the job passes, the runner also sends **the NAR of that one output**, without its closure.
3. Shelter checks the NAR, writes an index of its files, and keeps it as an asset of the project.
4. The end of the job and the switch to the new deployment are one database transaction.
5. A second listener serves the files. It reads each one as a byte range of the stored NAR. Nothing is unpacked.

NARs are stored uncompressed (`nix_cache.rs:240`), and assets can be read by range (`Storage::read_asset`). So a file costs one index lookup and one range read, on disk and on S3.

**No pins are needed.** The site's NAR has its own asset reference, `SITES`, next to `NARS` of the binary cache. The cache cleanup removes only `NARS` references, so it can't take a deployed site away. Equal bytes are still stored once per project.

## `shelter.toml`

Optional, at the root of the commit. Without it, the package is `site`.

```toml
[site]
package = "site"   # packages.<system>.site
spa = true         # unknown paths without a dot give index.html
```

At most 64 KiB, a regular file, unknown keys are errors. It is read on the server from the commit, not in the VM. It can't change who sees the site, its domain, or its headers.

## Who may deploy what

| | Production | Preview |
| --- | --- | --- |
| Built from | the default bookmark, after its job passed | the head of an open or draft proposal, after its check passed |
| Runner | the server, the project's own runners, or one that an admin allowed to run effects (`ci_runners::TRUSTED`) | any runner of the project |
| Goes live | by itself | by itself if someone who has a role when the check ends pushed the commit, else after "Show preview" |
| Bytes come from | that job's own upload | that job's own upload |

* **Production never uses the bytes of the binary cache.** The cache keeps the first NAR of a store path (`put_nar`, `cache_storage.rs:122`), whichever runner sent it.
* While production is on, trunk jobs for the site's system go only to trusted runners. This is one more condition in `may_take_job` (`ci_runners.rs:497`), like the one for private inputs. Without a trusted runner, production can't be switched on. If the last one goes away, trunk jobs wait, as they do today when a system loses its runner.
* The trust is checked again when the job ends.
* Who pushed is in the table `site_pushes`, which has only pushes and edits made by hand. `proposal_revisions.actor_id` is no proof: it also names who opened a proposal from an outsider's bookmark, who merged a part, and for whom the server updated a pin. Without a row, the commit is an outsider's. A collaborator who pushes on top of an outsider's commits vouches for all of them.
* A preview that waits never goes online by itself, even if whoever pushed it gets a role later. Only the head gets a preview: a late check of an older commit shows nothing.
* On several systems, the preview is that of production's system, else of the server's own, else of the first one.
* The other deploy bookmarks and wikis have no site. A wiki has no CI, and hosting refuses every subproject.

## Data

SQL constants in `sites.rs`, added to the list in `db::sync_schema`. Each foreign key gets an index (`every_foreign_key_has_an_index`).

```sql
CREATE TABLE IF NOT EXISTS site_environments (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
  proposal_id TEXT UNIQUE REFERENCES proposals (id) ON DELETE CASCADE, -- NULL: production
  label TEXT NOT NULL UNIQUE,          -- first part of the host; the domain is configuration
  domain TEXT UNIQUE,                  -- custom, production only
  system TEXT NOT NULL,                -- whose job builds the site
  everyone INTEGER NOT NULL DEFAULT 0,
  open_inputs TEXT NOT NULL DEFAULT '[]', -- private inputs that a maintainer allowed for production
  active_id INTEGER REFERENCES site_deployments (id) ON DELETE SET NULL,
  was_open INTEGER NOT NULL DEFAULT 0, -- everyone could open it once, so browsers may have a worker
  hosted INTEGER NOT NULL DEFAULT 1,   -- whether this server hosts sites, set when it starts
  renew INTEGER NOT NULL DEFAULT 0,    -- the next site goes online even if it is unchanged
  rerun_job_id INTEGER,                -- the job that ran again as it passed without the site
  created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS site_production
  ON site_environments (project_id) WHERE proposal_id IS NULL;

CREATE TABLE IF NOT EXISTS site_deployments (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  environment_id INTEGER NOT NULL REFERENCES site_environments (id) ON DELETE CASCADE,
  job_id INTEGER NOT NULL,
  commit_id TEXT NOT NULL,
  store_path TEXT NOT NULL,
  nar_id TEXT,                         -- NULL if it failed
  spa INTEGER NOT NULL,
  private_inputs TEXT NOT NULL,        -- JSON: all pinned projects and `source_fetch`
  state TEXT NOT NULL CHECK (state IN ('pending', 'waiting', 'ready', 'failed')),
  reason TEXT,                         -- why it waits or failed
  approved_by TEXT REFERENCES users (id) ON DELETE SET NULL,
  created_at INTEGER NOT NULL
);

-- Who pushed a commit by hand, and so vouches for its preview.
CREATE TABLE IF NOT EXISTS site_pushes (
  project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
  commit_id TEXT NOT NULL,
  user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
  PRIMARY KEY (project_id, commit_id, user_id)
) WITHOUT ROWID;

-- In storage.rs, like shelter_nars. Owns the asset reference SITES.
CREATE TABLE IF NOT EXISTS shelter_site_nars (
  project_id BLOB NOT NULL, nar_id TEXT NOT NULL,
  size INTEGER NOT NULL,
  files TEXT NOT NULL,  -- the index, JSON; last, so that size is read without it
  PRIMARY KEY (project_id, nar_id)
);
```

`shelter_site_nars` is not `WITHOUT ROWID`, because SQLite then reads whole rows, with their index, to compare keys; `size` counts the NAR and its index.

Plus `projects.site_previews` (`bool`, off).

"Active" is only `active_id`. There is no second flag that could disagree. The push that a job belongs to gives the order, whenever its build ends.

**Labels.** `<project>-<number>-<id>` for a preview, `<project>-<id>` for production. `<project>` is the name in `a-z0-9-` without double hyphens, cut to 40 characters. `<id>` is 10 random characters. That is at most 62, below the DNS limit of 63. A label never changes with a rename or a move, and is never used again.

## States

| State | Meaning | Next |
| --- | --- | --- |
| `pending` | the NAR is stored, its job has not ended | `ready`, `waiting`, `failed`, or deleted if the job didn't pass |
| `waiting` | needs a maintainer | `ready` by approval; deleted when a newer one comes |
| `ready` | can be served | stays until it is cleaned up |
| `failed` | the output is no site, or too large | stays until the next one |

* **At the end of a job** (`try_store_outcome`, `ci_automation.rs:638`), `sites::settle` runs in the same transaction:
  1. If the job didn't pass, or a newer push has passed (`ci_effects::newer_push`), its row goes. So an older build that ends late can't replace a newer one.
  2. A job that passed without its site, for example because production went on meanwhile, runs once more. If it still has none, a failed deployment says so. For a preview, two checks of the same head share that one extra run. A site that could not be stored fails at once, with the reason.
  3. The row becomes `waiting` or `ready`. A `ready` one becomes `active_id`.
* **Unchanged site.** If the newest `ready` deployment has the same store path and the same `spa`, the job sends no NAR and nothing changes. Two exceptions: "Deploy trunk" always takes a new upload, and a site that a private input closes to everyone is sent again, as the input may be gone. A proposal that doesn't change the site gets no preview. Its plan decides that once, and the job keeps it in `sandbox_jobs.site_as_trunk`, as trunk may move or be evaluated again before the check ends.
* **Rollback** sets `active_id` to an older `ready` deployment. It holds until a push changes the site or someone presses "Deploy trunk", and ends a "Deploy trunk" that still runs.
* **A failed site doesn't fail the job.** The packages are fine. The card and the preview show the reason. It can have what the build printed, so visitors without an account see only that the preview failed.

## Who can open a site

One function, `site_access::may_view`:

| | Rule |
| --- | --- |
| Production, public project or "Everyone" on | everyone |
| Production, otherwise | who can read the project (`access::may_read`) |
| Preview | who can read the project **and** may see the CI output of that commit (`OutputAudience::refusal`). For public projects, everyone, if the site has no private input or a maintainer published it anyway. |

* **Private inputs.** A site that everyone can open may hold the source of a private input. If everyone could otherwise open the site, a new deployment with a private input that is not in `open_inputs` becomes `waiting`, and the old one stays live. Until then, nobody sees the new one, also not those who can read the input. A maintainer who can read that input allows it by name. If they can't read it, the page says so without its name. For production, that also counts for later deployments, as people review what lands on trunk. For a proposal it counts for that commit only, which its deployment keeps by leaving the input out of its `private_inputs`: whoever pushes the next one may not be able to read the input.
* A deployment keeps all pinned projects. Which of them are private now is looked up on each request and at the end of a job, so a site also closes when its input becomes private or is deleted. A new deployment that still pins a deleted input waits until the lock file changes, because nobody can allow an unknown input. If a project becomes public, a site with an input that nobody allowed stays with its readers.
* Readers of the project get no such check. They can already download the same bytes from the binary cache (`agent-docs/nix-cache.md`).
* An answer of `may_view` is kept for 30 seconds. So a lost role, a ban, or a private project closes the site within 30 seconds.

## Sign-in handoff

The Shelter session never reaches a hosted domain.

1. The browser opens `https://H/page` without a site session. The site listener sets `__Host-shelter-state=S` (random, 10 minutes, kept if it is there already, so that several tabs work; it also counts how often the browser came back without being let in). It redirects to `<origin>/api/v1/sites/sign-in?host=H&next=/page&state=SHA256(S)`.
2. Shelter looks `H` up in the database. Signed-out people go to `/sign-in?next=…` first. If `may_view` allows it, Shelter keeps a random ticket in memory for 60 seconds, with the environment, the user, their session key, the state, and `next`. It redirects to the environment's own host, not to the text in the URL.
3. `https://H/_shelter/session?ticket=…` takes the ticket out of memory. The environment and the state cookie must match. Then it sets `__Host-shelter-site` and redirects to the stored `next`.

| Risk | Answer |
| --- | --- |
| Ticket used twice | Taking it removes it. A restart drops all tickets, and the browser starts again. |
| Ticket for another host or user | It names one environment and one user. |
| Login CSRF: someone else's ticket in my browser | The ticket needs the state cookie of the browser that started. |
| Open redirect | The host comes from the database. `next` must start with one `/`, not `//` or `/\`, have no control characters, and at most 2 KiB. One whose escaped form would need a larger header buffer in a proxy loses its query, or becomes `/`. |
| Ticket in logs or referrers | The site listener logs paths without the query. The answers have `Referrer-Policy: no-referrer` and `no-store`. |
| Sign-out, ban, lost role | The site cookie is signed, names the Shelter session, and lasts 8 hours. Each request checks that the session is still live, and `may_view`. |

The cookie is signed with a key derived from the auth key, like `challenge_key` in `AuthRuntime`. Nothing is stored for it. It works only on the host that set it: whoever gets a custom domain later also gets the cookies that browsers have for it. Only page loads are redirected. Other requests without a session get `401`.

If `--origin` has no `https`, as in development, the same cookies come without `Secure` and `__Host-`.

## The two listeners

| | Main (`--listen`) | Sites (`--sites-listen`) |
| --- | --- | --- |
| Serves | Shelter | sites only: no Shelter route, session, or page cache |
| Host below a hosting domain | `421`, before anything else | looked up |
| Any other host | as today | custom domain, else `404` |

Reading the host, in `site_listener.rs`:

* Exactly one `Host`, or the HTTP/2 authority. If a request has both and they differ: `400`.
* Lower case, without port and one final dot. Then an exact lookup by label and domain, or by custom domain. There is no pattern to confuse.
* `X-Forwarded-Host` and `X-Forwarded-Proto` are ignored. The scheme is known from the configuration. `X-Forwarded-For` counts only for the limit of downloads.
* The host is read for each request, not for each connection: browsers share HTTP/2 connections below one wildcard certificate.
* Shelter's own name must not be in a certificate of a hosting domain.

The server refuses to start if one of the hosting domains and the host of `--origin` contains another. It warns if two of them have the same last two parts, as they are then the same site for a browser. For names below `localhost` there is no warning, and the origin may be `localhost` itself.

## Answers

| Request | Answer |
| --- | --- |
| A file | the file |
| A folder without `/` | `308` to the folder. The `Location` comes from the index, not from the request, so `//evil.example` can't get into it. |
| A folder with `/` | its `index.html` |
| Unknown, `spa`, no dot in the last part | `/index.html` with `200` |
| Unknown | the site's `/404.html` with `404`, else a plain "Not found" |
| `/_shelter/…` | Shelter's own; hides files of that name |
| Not `GET` or `HEAD` | `405` |

* The path is decoded once and looked up in the index. No file system path is ever made of it.
* `ETag` is the SHA-256 of the file. `If-None-Match`, `If-Range`, and one byte range work.
* Types come from `mime_guess`, which is in the lock file already. Text gets `charset=utf-8`.
* The reverse proxy may compress. Shelter doesn't.

**Headers.** A repository can't set any in 9A. Shelter sends:

| Header | When |
| --- | --- |
| `X-Content-Type-Options: nosniff` | always |
| `Cache-Control: public, max-age=0, must-revalidate` | everyone may open it |
| `Cache-Control: private, no-cache` | otherwise |
| `Cross-Origin-Resource-Policy: same-origin`, `X-Frame-Options: SAMEORIGIN`, `Referrer-Policy: same-origin` | otherwise |
| `X-Robots-Tag: noindex` | previews, and production that not everyone may open |

**Neighbours.** All previews share a domain, so for a browser they are the same site, and `SameSite` doesn't separate them. A site that not everyone may open therefore refuses requests with `Sec-Fetch-Site: same-site` or `cross-site`, unless they load a page in a tab (`navigate`, `document`, `GET`). Otherwise one preview could load the scripts of another with the reader's cookie.

**Service workers.** Only production that everyone may open gets them. A worker could show a page after the reader lost access, or an old commit. So all other hosts answer requests with `Service-Worker: script` with a script that unregisters the worker. That ends one from the time when a site was open. It could still read files before that, with the reader's cookie. So a sign-in to a site that was ever open to everyone (`site_environments.was_open`), and each sign-in on a custom domain, which another server may have had before, also sends `Clear-Site-Data: "storage"`, and a site that is open now ends the site session of a browser.

## What a NAR may hold

`NarReader` in `ci_repro.rs:676` moves to `src/server/nar.rs`. It then also gives each file's offset and each link's target. The reproducibility check goes on using it.

* The output must be a folder. NARs only have files, folders, and links, so there are no devices or sockets.
* A link must stay inside the output. One to its own store path counts as inside. At most 40 hops.
* A link to another store path is an error. A site is one output, and serving its closure would publish more than anyone asked for.
* Names must be UTF-8. The executable bit means nothing.

## Limits

| What | Limit | Beyond it |
| --- | --- | --- |
| NAR of a site | 256 MiB, like a rebuild's | `failed` |
| Files, folders and links | 20,000 | `failed` |
| A path | 1,024 bytes | `failed` |
| Sites of a project together | 2 GiB | waiting ones go first, then old production ones, then previews, those that are offline first and then those built longest ago. The active production site stays. If that is not enough: `failed` |
| Kept for rollback | 10 production deployments | the oldest go |
| Kept for a preview | the active one, and the newest that waits or failed | |
| Previews of a project | 50 | offline ones go first, then the one built longest ago. Its address stays. An outsider's waiting preview replaces none that is online |
| Preview of a closed or merged proposal | offline at once, deleted after 7 days | |
| Responses over 64 KiB at once, to visitors | 256 in all, 64 for each site, 32 for each client address (IPv6: each /64 network) | wait up to 30 seconds, then `503`, `Retry-After: 10` |
| The same, to signed-in readers (slice 4) | places of their own | the same |
| Indexes read from the database at once | 4 | wait |
| Slow clients | those of `visitors::hold` | the download breaks off |
| Indexes in memory | 32 MiB (`ByteLru`) | the least used go |
| Tickets in memory | 10,000, 100 for each session of Shelter | the oldest go |

Fixed, not options. The client address is that of the sign-in limits: `X-Forwarded-For` from `--trusted-proxies`. Limits on the rate of requests belong in the reverse proxy: nginx has `limit_req`, Caddy needs a module. The examples below have none.

## Project changes

| Change | Effect |
| --- | --- |
| Rename or move | Addresses stay. |
| Deletion | The site is online until the project is really deleted, after its seven days. Then rows cascade, and `Storage::delete_records` drops the `SITES` references, too. |
| Private | Production closes to visitors unless "Everyone" is on. The dialog says so if it is. |
| Public | Production opens to everyone, apart from the private inputs above. |
| Hosting off | The environment is deleted after a confirmation, with its address and domain. |
| Admin takedown | A server admin maintains every project, and switches hosting off. |

## Settings

Server, all three or none. Without them, there is no hosting and no Hosting section.

| Option | Variable | Example |
| --- | --- | --- |
| `--sites-listen` | `SHELTER_SITES_LISTEN` | `127.0.0.1:7071` |
| `--preview-domain` | `SHELTER_PREVIEW_DOMAIN` | `example.net` |
| `--site-domain` | `SHELTER_SITE_DOMAIN` | `example.org` |

Project, section **Hosting**, for maintainers:

| Control | Text |
| --- | --- |
| Switch | Production |
| Link | `https://web-k3f9x2ab7q.example.org` |
| Choice | Open to: Readers of the project · Everyone |
| Field for server admins, read only for other maintainers | Custom domain |
| Under it, once saved | CNAME to `web-k3f9x2ab7q.example.org` |
| Switch | Previews |

Switching production on starts trunk's checks (`run_trunk_checks`), which builds the site. Switching previews on builds nothing: a proposal gets one with its next check. Off asks first.

Everything else:

| Place | Text |
| --- | --- |
| Flake page, card **Site** | the link, to the custom domain if there is one, the commit, the time; earlier ones with "Roll back"; "Deploy trunk" |
| Proposal header | "Preview" (link); "Preview of `1a2b3c4d`" if the head is newer; "Preview failed" with the reason |
| Proposal, outsider's commit | "Preview waits for a maintainer"; maintainers get "Show preview" |
| Waiting for inputs | "Contains private inputs: `alice/secret-lib`"; button "Publish anyway" |
| Hosting off, dialog | "Turn off hosting? The site goes offline and its address is given up." With a custom domain: "… its address and example.org are given up." |
| Previews off, dialog | "Turn off hosting? The previews go offline and their addresses are given up." |
| Visibility dialog, added line | "Its site stays open to everyone." |

A change calls `state.live.touch`, so that open pages update.

## Errors

| Where | Text |
| --- | --- |
| No such package | Trunk has no package `site`. Or: The proposal has no package `site`. |
| Not a folder | The package `site` is a file, not a folder. |
| Outside link | `assets/logo.svg` links to another store path. Copy the file into the output, for example with `cp -L`. |
| Too large | The site has 310 MiB. The limit is 256 MiB. |
| Too many files | The site has 24,112 files and folders. The limit is 20,000. |
| Space | The project's sites have no room for this one. |
| `shelter.toml` | `shelter.toml`: unknown key `sites`. |
| Switching on | No runner of this project may deploy. Allow one to run effects, or add one for the project. |
| Approval too late | The proposal has a newer commit. Look at it first. |
| Inputs that the maintainer can't read | Contains private inputs that you can't read. |
| Stale page | This site no longer waits. Look at the newest one. Or: The private inputs of the site changed. Look at them again. |
| Domain taken | This domain belongs to another site. |
| Domain not allowed | Use a full domain name that is not below Shelter's own domains. |
| Page: unknown host, or no right to open the site, after a sign-in to Shelter | No site at this address. |
| Page: nothing yet | Nothing is deployed here yet. |
| Page: closed proposal | This preview has ended. |
| Page: ticket failed | Signing in didn't work. Open the page again. |

"Nothing is deployed here yet." and "This preview has ended." are only for people who may open the site. Everyone else gets the same as on a host without a site, so that nobody learns of a private one: a page load goes to the sign-in, and Shelter says "No site at this address." after it. Any other request gets `401`.

## API and CLI

| Route | For |
| --- | --- |
| `GET /api/v1/projects/{o}/{p}/sites` | readers: production, its deployments, previews |
| `POST …/sites/rollback` `{ "deployment": 12 }` | maintainers |
| `POST …/sites/deploy` | maintainers |
| `GET /api/v1/sites/sign-in` | browsers |
| `GET /api/v1/sites/custom-domain?domain=` | a reverse proxy that asks before it gets a certificate |

```
shl site status [--json]
shl site rollback [DEPLOYMENT]     # default: the one before
shl site deploy
```

`shl proposal view` shows the preview's address. Approvals are on the web only.

## Slices

Each one can land by itself. Hosting is off until the server has its three options.

### 1. NARs as file trees

* `src/server/nar.rs` (from `ci_repro.rs`), `src/server/site_files.rs` (index, limits, path lookup), `storage.rs` (`SITES`, table, `delete_records`), `cache_storage.rs` (`put_site`, `trim_sites`).
* **Check:** unit tests with small NARs: links inside, outside, in a loop, and to the own store path; a file as root; names that aren't UTF-8; each limit; `..`, `%2e%2e`, `%00`, `//` and backslashes in a request path. A file read by range has the same bytes as in the NAR. A cache cleanup and a cleaned site with the same NAR leave each other alone. Time the index of 20,000 files.

### 2. The site listener

* `src/main.rs` (options, second listener, `421` layer), `src/server/site_listener.rs`, `src/server/sites.rs` (tables, labels), `db.rs`.
* A plain Axum router. Both servers end with `background.closed()` and are joined in `Background::serve`.
* In a `treat dev` session, the old process still has the port when the new one starts. The second bind tries again until it is free, under the same condition as `data_lock::take`.
* **Check:** `src/tests/sites.rs` sends requests with each kind of host to both routers: right, unknown, with port, final dot, upper case, two hosts, authority that differs, preview host on the main listener, Shelter's host on the site listener. Tests for the whole table of answers.

### 3. Production from CI

* Playpen `session.rs`: `NixSession::export_nar(drv, out, max)`, which builds the output `out` and prints `nix-store --dump`. Modeled on `build_scip`; no new image.
* `shelter-proto/src/runner.rs`: `BuildPlan::site`, `RunnerFileKind::SiteNar` (256 MiB), `RUNNER_PROTOCOL` 5. `shelter-effects/src/nix.rs`, `shelter-runner` (`worker.rs`, `backend.rs`), `ci_guest.rs`.
* `ci_automation.rs`: `plan_builds` sets `site`; `build_bookmark` and `finish_trunk_job` hand the file to `sites::ingest`; `try_store_outcome` calls `sites::settle`. `ci_runner_files.rs`: only trusted runners may send one for a trunk job. `ci_runners.rs`: the claim rule.
* Settings section, Flake card, REST, CLI.
* **Check:** `FakeVm` tests as in `src/tests/runner.rs`: a push deploys; an unchanged one doesn't; an older job that ends late changes nothing; a failed job leaves the old site; an untrusted runner gets no trunk job and can't upload; a rollback holds until the next change; a server stop between upload and end leaves nothing live. Then one real push on a development server, opened in a browser at `*.site.localhost`.

### 4. Private sites

* `src/server/site_access.rs`, `src/routes/api/v1/sites/sign-in/get.rs`, `auth.rs` (derived key, a public form of `is_live`), `ci_shelter_pins.rs` (`OutputAudience::private_inputs`).
* **Check:** tests for each row of the risk table: second use, other host, other browser, late, bad `next`, sign-out, ban, lost role, project made private. A request with `Sec-Fetch-Site: same-site` gets no file. A service worker script gets one that unregisters the worker. A new private input waits, and the old site stays. A browser test with two users.

### 5. Previews

* `plan_proposal`, `ci::check_proposal` and `Worker::proposal` export the site after a passed check. `RUNNER_PROTOCOL` 6, as an older runner would never send a preview. `site_previews.rs`: approval, cleaning (hourly, and after each deployment). `proposals/dto.rs` and the proposal header.
* **Check:** a collaborator's commit goes live; an outsider's waits; the next push waits again while the approved one is served; an approval of an older commit is refused; a commit without site changes gives no preview; closing ends it at once, reopening brings it back; the limits remove the right ones.

### 6. Custom domains and operations

* `src/routes/api/v1/sites/custom-domain/get.rs`: `200` only for the custom domain of an environment, else `404`. One indexed lookup. Preview and default hosts get `404`, since they have the wildcard certificates. The route is optional: nothing else relies on it.
* Docs: `docs/operations.md` ("Hosted sites"), `README.md` (options), `docs/cli.md`, `agent-docs/README.md`, `agent-docs/database-schemas.md`.
* **Check:** tests for `custom-domain` and for refused domains. One run each with a local Caddy and a local nginx, with the documented files and a CA of their own: a site, a preview, a custom domain, and a WebSocket of Shelter.

## Operations

| Record | Value |
| --- | --- |
| `*.example.net` A, AAAA | the server |
| `*.example.org` A, AAAA | the server |
| Custom domain | CNAME to the default address, or A and AAAA |

### What the proxy has to do

| Topic | Rule |
| --- | --- |
| Hosts | Shelter's origin goes to the port of `--listen`. The hosting domains and all custom domains go to that of `--sites-listen`. |
| Host name | Pass the original `Host`, or the authority of HTTP/2 and HTTP/3, as `Host`. The site listener picks the site by it. |
| HTTPS | HTTPS outside, plain HTTP to Shelter. A wildcard certificate for each hosting domain. No certificate has both Shelter's name and a hosting domain. |
| WebSockets | Pass upgrades to the port of `--listen`. |
| Answers | Don't cache or buffer private ones. |
| Request headers | Pass them unchanged. Without `Sec-Fetch-*` and `Service-Worker`, Shelter can't refuse what [neighbours and service workers](#answers) must not get. |
| `X-Forwarded-For` | Add the client's address, for both ports. Shelter believes it only from `--trusted-proxies`. Without it, all visitors share the limits of one address. |
| Compression | Optional. `ETag`s may become weak. |
| Unlisted names | They go to the port of `--sites-listen`, never to Shelter. |

Without a proxy, public sites work over HTTP. Signing in, and so private sites, needs HTTPS or `localhost`.

A proxy that gets certificates on demand can ask `/api/v1/sites/custom-domain?domain=` first: `200` for the custom domain of a site, else `404`. Without that, set up the certificates of custom domains by hand.

### Caddy

`<provider>` is the module of the DNS provider, which Caddy has to be built with. Its token can change the zone, so give it only the hosting domains.

```caddyfile
{
	on_demand_tls {
		ask http://127.0.0.1:7070/api/v1/sites/custom-domain
	}
}

shelter.example.com {
	reverse_proxy 127.0.0.1:7070
}

*.example.net, *.example.org {
	tls {
		dns <provider> {env.DNS_API_TOKEN}
	}
	encode zstd gzip
	reverse_proxy 127.0.0.1:7071
}

https:// {
	tls {
		on_demand
	}
	encode zstd gzip
	reverse_proxy 127.0.0.1:7071
}
```

### nginx

Inside `http`. The certificates come from any ACME client with a DNS challenge.

```nginx
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      close;
}

server {
    listen 443 ssl;
    listen [::]:443 ssl;
    listen 443 quic;
    listen [::]:443 quic;
    http2 on;
    server_name shelter.example.com;
    ssl_certificate     /etc/ssl/shelter/fullchain.pem;
    ssl_certificate_key /etc/ssl/shelter/key.pem;
    add_header Alt-Svc 'h3=":443"; ma=86400' always;

    client_max_body_size 0;
    location / {
        proxy_pass http://127.0.0.1:7070;
        proxy_http_version 1.1;
        proxy_buffering off;
        proxy_request_buffering off;
        proxy_read_timeout 1h;
        proxy_set_header Host $host;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $connection_upgrade;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    }
}

server {
    listen 443 ssl default_server;
    listen [::]:443 ssl default_server;
    listen 443 quic reuseport default_server;
    listen [::]:443 quic reuseport default_server;
    http2 on;
    server_name *.example.net *.example.org;
    ssl_certificate     /etc/ssl/sites/fullchain.pem;
    ssl_certificate_key /etc/ssl/sites/key.pem;
    add_header Alt-Svc 'h3=":443"; ma=86400' always;

    gzip on;
    gzip_vary on;
    gzip_types text/css text/javascript text/plain application/json application/wasm image/svg+xml;
    location / {
        proxy_pass http://127.0.0.1:7071;
        proxy_http_version 1.1;
        proxy_buffering off;
        proxy_set_header Host $host;
        proxy_set_header Connection "";
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    }
}
```

`$host`, because `$http_host` is empty over HTTP/3. It has no port, so on another port than 443 the main server needs `$host:$server_port`.

A custom domain gets a `server` like the last one, with its own certificate and without `default_server` and `reuseport`.

`docs/operations.md` gets both files and the NixOS module for nginx, each after a run with it.

### Cloudflare as DNS provider

One example of a provider.

* In Caddy: the module [caddy-dns/cloudflare](https://github.com/caddy-dns/cloudflare) and `dns cloudflare {env.CF_API_TOKEN}`. The token needs `Zone.Zone:Read` and `Zone.DNS:Edit` for the hosting domains only. On NixOS, `caddy.withPlugins` adds the module (not checked).
* Set the wildcard records to "DNS only", not "Proxied". TLS then ends at your own proxy, which sees the addresses of visitors. A custom domain in another Cloudflare account can point there by CNAME, which a proxied target refuses with [error 1014](https://developers.cloudflare.com/support/troubleshooting/http-status-codes/cloudflare-1xxx-errors/error-1014).
* A custom domain on Cloudflare should be "DNS only" too. Else a certificate on demand may fail there (not checked).

### One domain for everything

With `shelter.example.com`, `previews.example.com` and `sites.example.com`, all three are the same site for a browser. A hosted page can then set cookies for `example.com`, which Shelter gets too, and `SameSite` doesn't keep its requests from Shelter. Shelter's `__Host-` cookies can't be replaced, but until Treat reads them byte by byte, one cookie with a letter outside ASCII signs people out of Shelter. So use domains of their own if you host pages of people you don't trust.

### Development

`npm run dev -- --origin http://localhost:3000 --sites-listen 127.0.0.1:7071 --preview-domain preview.localhost --site-domain site.localhost`. Links then use `http` and the port. Browsers that don't resolve `*.localhost` need entries in `/etc/hosts`.

## Risks that stay

* **Neighbouring previews.** A preview can set cookies for the whole preview domain. It can't replace `__Host-` cookies, but it can set so many that other previews fail until the cookies are cleared. An entry in the Public Suffix List would end this. The list asks for two more years of registration, and says that projects without thousands of users are likely to be declined. So plan without it.
* **Bad content.** One phishing preview can get the preview domain blocked in browsers. Approvals and the separate domain limit that to previews.
* **30 seconds** of access after it ended.
* **Hostile service workers.** One from the time when a site was open can go on for about a minute after a reader signs in, in Firefox, and read files with their cookie. In Chromium it ends at the sign-in.
* **CI trust.** Whoever moves trunk decides what production shows. A bad build cache reaches the site, too (`docs/operations.md`, "After a bad trunk commit").

## Left out of 9A

`shelterDeploy` in the flake, an output chosen in the settings, response headers from the repository, clean URLs (`/about` for `about.html`), expiry times of previews, a secret for `custom-domain`, sites on the main listener, unpacked copies on disk, a host for each deployment, bandwidth limits, sites of other bookmarks, MCP tools for sites.

---

# 9B: apps in microVMs

`[app]` in `shelter.toml`: `package`, `port` (1024 to 65535), `health`. Environments, hosts, access, approval and rollback are those of 9A.

## Corrections

* **Where.** Not in `playpen-nix`. `shelter_effects::Executor` already owns a Playpen runtime and starts exported closures. Apps get a runtime of their own like it, with its own state directory: a runtime locks its directory. They run on the server only.
* **Closure.** From the same job as the site, with `NixSession::export`, from a trusted runner for production. It is kept as an asset, like a site.
* **Restarts.** A VM dies with the server process. So each restart of Shelter stops every app, and the next request starts it cold. The plan must live with that.
* **Snapshots.** One of a running app holds its secrets, keys and random state. Playpen gives the guest's kernel new randomness after a restore, but not the program's own generator, and two copies would share it. So there is no snapshot of a running app. The only snapshot is of a VM with the closure in its store, **before** the app starts and before it gets any secret. The old plan had this for apps with `/data`; now it is for all.
* A snapshot fits only its image and CPU, and works only on x86-64. A cold start must always work. While one is written, the VM's memory limit rises by eight times its RAM.
* **Pause** saves CPU, not memory. The budget therefore counts the memory of paused VMs.
* **`/data`** is a virtio-fs share, which only the guest's root can write. PostgreSQL refuses to run as root, so it doesn't work there. SQLite needs a test with a killed VM before anyone is promised anything.
* **Blue and green** doesn't work with `/data`: the new VM can't be checked while the old one has the directory. Such a change stops the old VM, starts the new one, and goes back if it isn't healthy. A rollback doesn't undo changes to the data.
* The old plan's wake times are guesses. Measure them.

## Slices

1. **Apps without data.** Cold start, health check, proxy with WebSockets, logs (last 256 KiB), stop when idle, limits. One start for all waiting requests. The proxy sets `X-Forwarded-*` itself and removes `__Host-shelter-*` cookies in both directions. No network by default.
2. **Sleep.** Pause after 60 seconds, stop after 10 minutes, the clean snapshot for faster starts. An open WebSocket counts as use. Ships only if it is measurably faster than a cold start.
3. **Secrets and hosts.** HTTP secrets stay on the host (`EgressPolicy`), as for effects. `project_secrets` gets the availability "apps" and a mark for previews. A `file` secret enters the VM.
4. **`/data`.** One directory for each production environment, one writer, a quota, a backup note. In `ProjectFiles`, so that it goes with the project.

First limits: 512 MiB and 1 CPU for each app, 8 VMs and 4 GiB for all, 100 requests at once for each app.

**Open risks:** memory shared with CI and debug VMs; untrusted code that runs for days instead of minutes; `/data` quotas on virtio-fs.

---

# 9C: Nix projects

Each item ships alone.

1. **What a package really costs.** For each path of a closure, the size that would go with it (dominator tree over `ClosureSnapshot`, `nix_diff.rs`). Two fields in `ClosureNodeView`, one sort in the closure explorer. Closures over 2,048 paths have no snapshot and so no answer.
2. **Fix a wrong hash.** Smaller than planned. CI fetches only sources whose URL it knows (GitHub, crates.io, Rust), with the hash that the flake names. A wrong one shows as `Source fetch rejected for …`, and only the last three are kept. `vendorHash` or `npmDepsHash` can't fail this way, as their builders have no network. So Playpen first has to report the name, the wanted and the found hash as data. Then `failure-context` gets the list, and the page a button that uses `file_edit::save`. The file is found with `tree-sitter-nix`, and changed only if the hash is there once.
3. **Where a NixOS option comes from.** A new evaluation next to `NixSession::eval_attr`, with files, values and priority. Limits and audience are those of `nix_eval.rs`. A file of an input that the viewer can't read has no link.
4. **NixOS test timeline**, read from the build log, and **badges** (CI, closure, reproducibility, CVEs) as SVG under REST, with the access of the page that they stand for. Two separate changes.

The `follows` clean-up is done: `flake_edit::add_follows` already edits `flake.nix`.

---

# 9D: remote builder for macOS (on hold)

`nix build` on a Mac would send Linux derivations to Shelter over `ssh-ng://`, each connection to a fresh VM without network. Not planned until someone needs it. If it comes back: nothing that a user uploads or builds may be kept, as the user picks the store paths and could poison later trunk builds. A derivation that downloads fails. Signing keys need a switch before they may log in. The first version has x86-64 only, as the protocol doesn't go through runners. The Mac needs a trusted user for `--builders`. It also opens a second public port.
