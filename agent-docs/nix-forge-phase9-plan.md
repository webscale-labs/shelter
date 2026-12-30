# Shelter Phase 9 plan: hosted sites and apps, more Nix help

Date: 2026-12-29. Status: 9A is built. Step 1 of 9B is being built, its other steps are outlines. 9C is being built. 9D is on hold.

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
| Data and secrets (9B) | Production and previews have secrets and hosts of their own. Previews never get production's, and start without `/data`. |
| Starts of apps (9B) | Cold or half-cold. No snapshots of running apps, so no memory of an app on disk. What an app writes is on the host's disk while it runs. |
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
* Who pushed is in the table `site_pushes`, which has only pushes and edits made by hand. `proposal_revisions.actor_id` is no proof: it also names who opened a proposal from an outsider's bookmark, who merged a part, and for whom the server updated a pin. Without a row, the commit is an outsider's. A collaborator who pushes on top of an outsider's commits vouches for all of them, so that the preview goes online. It gets [no secrets](#3-secrets-and-hosts) by that.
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
| Not `GET` or `HEAD` | `405`, but only to who may open the site. Others get what they get for every request (from 9B, slice 4) |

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
| WebSockets | Pass upgrades, to both ports. The sites need none, but apps do. |
| Answers | Don't cache or buffer private ones. |
| Request headers | Pass them unchanged. Without `Sec-Fetch-*` and `Service-Worker`, Shelter can't refuse what [neighbours and service workers](#answers) must not get. |
| `X-Forwarded-For` | Add the client's address, for both ports. Shelter believes it only from `--trusted-proxies`. Without it, all visitors share the limits of one address. |
| Compression | Optional. `ETag`s may become weak. |
| Unlisted names | They go to the port of `--sites-listen`, never to Shelter. |

Without a proxy, public sites work over HTTP. Signing in, and so private sites, needs HTTPS or `localhost`.

A proxy that gets certificates on demand can ask `/api/v1/sites/custom-domain?domain=` first: `200` for the custom domain of a site, else `404`. Without that, set up the certificates of custom domains by hand.

### Caddy

`encode` compresses a stream of events of an app too, but doesn't hold it back.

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

    client_max_body_size 64m;
    gzip on;
    gzip_vary on;
    gzip_types text/css text/javascript text/plain application/json application/wasm image/svg+xml;
    location / {
        proxy_pass http://127.0.0.1:7071;
        proxy_http_version 1.1;
        proxy_buffering off;
        proxy_request_buffering off;
        proxy_buffer_size 16k;
        proxy_buffers 8 16k;
        proxy_read_timeout 1h;
        proxy_send_timeout 100s;
        client_body_timeout 100s;
        proxy_set_header Host $host;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $connection_upgrade;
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

With `shelter.example.com`, `previews.example.com` and `sites.example.com`, all three are the same site for a browser. A hosted page can then set cookies for `example.com`, which Shelter gets too, and `SameSite` doesn't keep its requests from Shelter. Shelter's `__Host-` cookies can't be replaced, but a page can set so many others that Shelter fails for its readers until they clear them. So use domains of their own if you host pages of people you don't trust.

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

An app is a server program of a project. It runs in a Playpen microVM on the Shelter server, starts when someone opens its address, and stops when nobody uses it.

| Step | Gives | State |
| --- | --- | --- |
| 1 | Apps without stored data | planned below, off by default |
| 2 | Sleep instead of stop | outline |
| 3 | Secrets and hosts that an app may reach | [files with secrets](#3-secrets-and-hosts) are built, the network is an outline |
| 4 | `/data` | outline |

Hosts, access, approval, previews and rollback are those of 9A. An app takes the place of the site: an environment shows one or the other. Step 1 needs no change in Playpen (checked at `c793682`).

## The switch

One option turns apps on and says how much memory they may take. Without it there is no runtime, no VM, no route and no button for apps.

| Option | Variable | Example |
| --- | --- | --- |
| `--apps-memory-mib` | `SHELTER_APPS_MEMORY_MIB` | `6144`, for 8 apps at once |

* It has no default. It needs the three hosting options, `--ci-vmm` and `--ci-image`. The smallest value is 768, one app.
* A release build refuses it with `--ci-cgroup off`. A debug build only warns, as `npm run dev` can't use `self`.
* Without it, a commit with `[app]` gives a failed deployment: "This server runs no apps." The checks still pass.
* If it is taken away later, the app's address says the same to those who may open it, and the settings stay.

For `docs/operations.md`:

> With `--apps-memory-mib`, this server runs programs of its projects for as long as people use them. Only a virtual machine separates such a program from Shelter and from the other projects. It has no network. Whoever can push to trunk of a project with hosting picks the program, and so does everyone whose preview goes online. Leave the option out if you don't want that.

It stays off until the audit of Playpen's isolation is done. This plan takes that isolation as given.

### What 9B relies on

| Playpen gives | 9B uses it for |
| --- | --- |
| Root in the guest can't leave the VM or the jailed VMM | everything here |
| `Network::None`: no way to the host, the network, or another VM | step 1 has no other network |
| A read-only mount can't be written, nothing outside it can be read | the closure |
| Two VMs of one runtime can't see each other's files or sockets | apps of different projects |
| The cgroup limits memory, CPU time and processes of a VM from outside | the memory of all apps together |
| `scratch_mib` limits the disk of a VM, and its logs on the host stop growing | VMs that run for days |
| `kill` always ends the VM. All VMs end with the server | takedown, limits, restart |
| The host's client stands a hostile guest for days: output and forwarded connections have bounds | logs and proxy |

**For the audit:** apps are the first in Shelter to use `Sandbox::connect_port`. So vsock port 1025, `forward.sock` and `run_forward` in the agent carry bytes of strangers for the first time.

## `shelter.toml`

```toml
[app]
package = "web"                       # packages.<system>.web. Without it: app
command = ["bin/web", "--public"]     # the program in the package. Without it: bin/<package>
port = 8080                           # 1024 to 65535. Without it: 8080
health = "/healthz"                   # optional
secrets = ["SESSION_KEY"]             # optional, at most 16 names
```

* `[app]` or `[site]`, not both. With neither, the package is `site`, as in 9A. An empty `[app]` is enough for a package `app` with `bin/app`.
* `command`: the first part is a relative path without `..`. The rest are arguments, as they are. At most 64 parts and 8 KiB. There is no shell.
* `health` starts with `/`, has at most 1 KiB, and only visible ASCII.
* Memory, disk, limits, access and domain are not in the file.

An app runs on the server, so its package must be for the server's own system. A deployment for another system fails with a text that says so; the job still passes. `switch_on` already prefers the server's system.

## From the commit to the VM

```
CI job ── export_nar(drv, out, sink, 0)   builds it, names the store path
       └─ export([path])                  tar: manifest.json, nar/<hash>.nar
             │  own job, or PUT /files/site/site.export from a remote runner
             ▼
server ── Bundle::open checks every path, hash, size and reference
       └─ zstd ─▶ asset with the reference SITES
             │  at a start
             ▼
host dir ─ nix-cache-info, *.narinfo, nar/   mounted read-only
             ▼
guest ──── nix copy --from file://… (root) ─▶ the program (user agent)
```

**In the job.** `NixSession::export` builds nothing and has a fixed limit of 2 GiB. So `export_site` first calls `export_nar` with a limit of 0. That builds the output and gives its store path, but no bytes. Then `export` writes the closure.

| Part | Change |
| --- | --- |
| `SiteBuild` | `closure: bool`, and `max_bytes()`: 256 MiB for a site, 512 MiB for an app |
| `RunnerFileKind::SiteNar`, `SITE_NAR` | become `Site` and `SITE_FILE`, up to 512 MiB. The rights stay: trusted runners only for trunk, any runner for a preview, which gets [secrets](#3-secrets-and-hosts) only from a trusted one |
| `RUNNER_PROTOCOL` | 7. An older runner would send one NAR instead of a closure |
| `SiteExport` | stays |

**On the server.** `ingest` reads the tar with `nix_cache::Bundle::open`, the same check as for the binary cache. The package must be in it. `NarReader` looks whether the program is there: a missing one fails at once, and a link on the way counts as there. Then the tar is compressed and stored like a site.

* Production never uses bytes of the binary cache, as in 9A. The bytes come from the job's own upload.
* The tar holds the whole closure, so ten deployments hold glibc ten times. One tar needs no second table and no garbage collection. Compression makes up for a part of it. Sites and apps of a project share the 2 GiB of 9A.
* `SITES` is the reference for both. Cleaning, deleting a project and `trim_sites` work unchanged.

**Try before going online.** For production, `ingest` starts the new app once, before it stores the deployment, and stops it when it is healthy. If it doesn't start, the deployment is `failed` with the end of its log as the reason, and the old one stays online. So a broken push can't take production down. The try has two minutes, which a remote runner waits for anyway (`COMPLETE` in its `client.rs` is five). It waits for a place for 30 seconds at most, as the start may need 90. Without one, the app goes online untried. A preview is not tried: nobody may have approved it yet.

**At a start.** The server unpacks the asset into a new directory in `playpen/apps/files/` with `Bundle::write_cache`. It has the layout that `playpen-nix` uses: `nar/`, `log/`, `realisations/`, `nix-cache-info`, and one `narinfo` for each path from `Export::narinfo`. Nix can't create a missing folder on a read-only mount. The directory goes with the VM.

## The VM

`shelter_effects::app::AppRuntime` has a runtime of its own with the state directory `playpen/apps`, as a runtime locks its directory. It starts with the server and empties `files/`.

| Setting | Value | Why |
| --- | --- | --- |
| Image | that of CI | no new image. It has Nix for the import |
| `fs_slots` | one, read-only | the closure |
| `enable_ssh_agent` | off | effects only |
| Network | `Network::None` | also `localhost` of the host is out of reach |
| CPU, memory | 1, 512 MiB | |
| `memory_overhead_mib` | 256 | so at most 768 MiB on the host |
| `scratch_mib` | 2048 | the unpacked closure and what the app writes |

Two commands run in it:

1. As root: `nix --offline copy --no-check-sigs --from file:///run/shelter-app <path>`, and then `chown agent /home/agent`. The image makes that folder root's.
2. As `User::Agent` (1000): the program, in `/home/agent`. The working directory must be given, else it is root's `/workspace`.

It isn't root because many programs refuse that or are not made for it. The VM is what separates, not the user.

| Variable | Value |
| --- | --- |
| `PORT` | the port from `shelter.toml` |
| `PATH` | `bin` of the package, so that a tool that only the image has can't be used by mistake |
| `HOME`, `USER`, `LOGNAME`, `SHELL`, `LANG`, `TERM`, `IS_SANDBOX` | Playpen's |
| `<NAME>_FILE` | the path of the file with the secret `<NAME>`, in `/run/secrets` |
| `SHELTER_PREVIEW` | `1`, in previews only |

Nothing else, so no value of a secret and no name of a user. The app must listen on `127.0.0.1` or on all addresses: Playpen connects to IPv4 `127.0.0.1` only.

**Healthy** means: the port takes a connection, and with `health` a `GET` there answers `200` to `399`. The server asks every 100 ms. After that, only the end of the program counts. A program that hangs stays up, and its requests end with `504`.

What an app writes is in `scratch.img` in the server's data directory while it runs. It goes with the VM, or at the next start of the server after a crash.

## Starts and stops

The state is in memory, in `site_apps.rs`, one entry for each deployment. The database only knows the deployment.

| State | Meaning | Next |
| --- | --- | --- |
| asleep | no VM | starting, with the first request |
| starting | one start for all who wait | running, or failed |
| running | takes requests | asleep, or failed |
| failed | the start failed or the program ended by itself, also with code 0 | starting, with the first request after the pause |

* **One start.** The first request starts a task of its own. All others wait for its result on a `watch` channel. The start goes on if the visitor leaves.
* **Time.** 90 seconds for everything: unpack, boot, import, program, health. Two starts at once on the server, more wait.
* **Idle.** The app stops when no byte went through the proxy for 15 minutes. An open but silent connection doesn't count, or one forgotten tab would keep it up for days.
* **Crash.** Running requests end. The next request starts the app again, after a pause of 2 seconds that doubles with each failure up to 5 minutes. It is 2 seconds again after 10 minutes without a failure. Nothing starts an app without a request.
* **Every 5 seconds** one query asks which of the running deployments are still online. The others take no new request, and stop. This covers a deploy, a rollback, hosting switched off, a closed proposal, and a deleted project.
* **Stop.** Open requests get 10 seconds, then the program gets `SIGTERM`, and 5 seconds later the VM is killed.
* **Deploy.** The next request starts the new version, so visitors see one cold start. The old one takes no more requests. The old app goes first if its place is needed.
* **Rollback** makes an older deployment active, which then starts like any other.
* **Server restart.** All VMs end with the process, and each app starts cold with its next request. When the port closes, the proxy ends all its connections, also WebSockets, and the VMs are killed within the 20 seconds of `Background`.

### Places

Each app takes a place of 768 MiB. `--apps-memory-mib` divided by that gives the number.

1. A start takes a free place.
2. Else it stops the app that was idle longest, previews first. An app with an open request is never stopped for another one.
3. A preview never stops a production app. Previews get at most half of the places, but at least one, and at most two for each project.
4. If nothing is free, the visitor gets "All places for apps are taken."

### Memory next to CI

There is no common budget. With the default options, this can run at once:

| VMs | Guest memory |
| --- | --- |
| CI: one job, and one that fetches for it | 2 × 4 GiB |
| Effects | 2 × 4 GiB |
| Debug VMs | 4 × 4 GiB |
| Apps with `6144` | 8 × 0.5 GiB, at most 6 GiB on the host |

Apps don't wait for CI and don't stop for it. At the start, the server adds up all these limits and warns if they are more than `machine_memory()`.

## What a visitor sees

A page load is what `site_access::opens_page` says. Who may not open the app gets the same as on any other host, and starts nothing.

| Case | Page load | Any other request |
| --- | --- | --- |
| Starting | after 3 seconds `503`, "Starting…", `Refresh: 2` | waits until it runs, at most 90 seconds |
| Doesn't start, or in its pause | `503`, "The app doesn't start. Try again later.", `Retry-After` | the same |
| No place | `503`, "All places for apps are taken. Try again soon." | the same |
| Too many requests | waits 10 seconds, then `503`, "Too many requests at once" | the same |
| Program ended during the request | `502`, "The app stopped." | the same, or the answer breaks off |
| No valid answer, or it takes no connection | `502`, "The app gave no valid answer." | the same |
| No answer for 60 seconds | `504`, "The app took too long." | the same |

No page says why. That may show output of the program.

## The proxy

`site_proxy.rs`, with `hyper`'s HTTP/1.1 client. `hyper` and `hyper-util` are in `Cargo.lock` already. Each request gets a connection of its own from `connect_port`, which is dropped after the answer. So one visitor's bytes can never become the answer of another. The app isn't told so with `Connection: close`: many programs would then close right after an early answer to an upload, and the answer could get lost. Pooling can come later, if a measurement asks for it.

**Order of checks:** host, access, `/_shelter/`, method, neighbours, service worker, size, place, start, send. An app never gets a request that Shelter refuses, and `100 Continue` is only sent once Shelter reads the body for the app.

### Requests

| Topic | Rule |
| --- | --- |
| Methods | all but `CONNECT` and `TRACE` |
| Path and query | as they came, not decoded. `/_shelter/…` stays Shelter's |
| Framing | `hyper` reads the request and writes a new one. `Content-Length` and `Transfer-Encoding` come from the body, never from the client. Trailers are dropped. Any `Transfer-Encoding` but `chunked` gets `501`, and a body that breaks these rules `400` |
| An answer before the body has ended | `401` or `413`, for example, from the app or from Shelter. It goes out at once. The rest of the body is read and dropped, at most 64 MiB and until 60 seconds pass without a byte. An app that takes no more bytes still has its time to answer |
| Hop by hop | `Connection` and all that it names, `Keep-Alive`, `Proxy-*`, `TE`, `Trailer`, `Transfer-Encoding`, `Upgrade`, `HTTP2-Settings` are removed |
| `Expect` | removed. Shelter answers it itself |
| `Host` | the host of the site, in the form that links have |
| `X-Forwarded-For`, `-Host`, `-Proto` | set by Shelter, after the removal above. The address is that of the limits, for IPv6 its /64 network |
| `Forwarded`, other `X-Forwarded-*`, `X-Real-IP`, `Proxy` | removed, also with `_` for `-`, as CGI and WSGI mix the two up |
| `Cookie` | without Shelter's two cookies: `__Host-shelter-site` and `__Host-shelter-state`, or without `__Host-` if the origin has no HTTPS. All other bytes stay. The names are compared like in `cookies::value` |
| `Authorization` | stays, it is the app's |

### Answers

| Topic | Rule |
| --- | --- |
| Hop by hop | removed as above. Other `1xx` answers are dropped. Any `Transfer-Encoding` but `chunked` is no valid answer |
| `HEAD` and `304` | say a length only if the app does |
| `Set-Cookie` with one of Shelter's names | removed |
| `Clear-Site-Data` | removed. Its `cookies` [clears the whole registrable domain](https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/Clear-Site-Data), so one preview could sign people out of the others, and with one domain for everything out of Shelter |
| `X-Accel-*`, `X-Sendfile`, `X-Reproxy-URL` | removed. They are orders to the reverse proxy: [nginx](https://nginx.org/en/docs/http/ngx_http_proxy_module.html#proxy_ignore_headers) would serve its internal files |
| Body | passed on piece by piece, through `visitors::hold`, so a client that doesn't read ends |

Headers of `finish`, by who may open the app:

| Header | Not everyone | Everyone |
| --- | --- | --- |
| `Cache-Control` | `private, no-cache`, or `private, no-store` if the app says `no-store` | the app's, else `private, no-cache` |
| `X-Frame-Options`, `Cross-Origin-Resource-Policy`, `Referrer-Policy` | those of 9A, in place of the app's | the app's |
| `X-Robots-Tag: noindex` | always | previews, in place of the app's |
| `X-Content-Type-Options: nosniff` | if the app sets none | the same |

Service workers are as in 9A: only production that everyone may open gets them.

### Neighbours

An app that not everyone may open refuses what 9A refuses by `Sec-Fetch-Site`. That is not enough any more:

* **WebSockets.** Chromium [sends no `Sec-Fetch-*` with them](https://github.com/mdn/browser-compat-data/pull/31557). Another preview could open one with the reader's cookie.
* **Writes** of browsers without these headers.

So such an app also refuses a request whose `Origin` is not its own. `null` is allowed only with `Sec-Fetch-Site: same-origin`. An app that everyone may open gets everything and has to protect its own sessions.

Without the right to open it, every request but a page load gets `401`, on all hosts. Today a `POST` gets `405` before that check, which is wrong for an app whose reader was signed out.

### WebSockets

`GET` with HTTP/1.1, `Connection: upgrade` and `Upgrade: websocket`. Shelter sends exactly these two again, and all `Sec-WebSocket-*`. Any other upgrade, such as `h2c`, is dropped, and the request goes on without it. The app must answer `101` with `Upgrade: websocket`. A `101` that nobody asked for is a `502`. Then bytes go both ways, unread. Once one side has ended, the other has 10 seconds: many programs never notice that a client left. WebSockets over HTTP/2 are not supported: the reverse proxy speaks HTTP/1.1 to Shelter.

### Answers that never end

Streams of events and WebSockets may run as long as the app does. They end when the app stops, when the server stops, or when their reader may no longer open the app. Every 5 seconds the server asks that again, also if no byte flows, with the 30 seconds of `may_view`.

## Limits

| What | Limit | Beyond it |
| --- | --- | --- |
| Closure | 512 MiB unpacked, 4,096 store paths | `failed` |
| Requests and WebSockets at once | 512 in all, 100 for each app, 32 for each client address. Readers have places of their own, as in 9A | wait 10 seconds, then `503` |
| Body of a request | 64 MiB, and 60 seconds without a byte | `413` and `408`, or it breaks off |
| Head of an answer | 64 KiB, 100 headers | `502` |
| Head of a request | that of `hyper` | |
| Slow readers | those of `visitors::hold` | the answer breaks off |
| Output of a program | read at 1 MiB a second | the program waits |
| Disk of an app | 2 GiB | writes fail in the VM |

Fixed, not options. At the start, the server raises its limit of open files as far as it may, and warns if that is less than all of these need.

## Log

* The last 256 KiB of what the program prints, standard output and errors together, with a line for each start and end. For each deployment, the last 32 of them. In memory only: a restart of the server empties them.
* **Who.** Everyone with a role in the project who may see the CI output of that commit (`OutputAudience::refusal`). Readers of a public project don't, as the log can hold what visitors sent.
* The values of the secrets that the program got show as `***` (`shelter_effects::Mask`). Shelter's own two cookies never reach it.
* Nothing of it goes into the server's log. The web shows it as text. The CLI removes control characters on a terminal (`display::plain`).

## Data

Five columns in `site_deployments`:

```sql
  app TEXT,   -- JSON of [app]: command, port, health, secrets, hosts. NULL: a site
  trusted_build INTEGER NOT NULL DEFAULT 0, -- this server built it, or a runner that might have secrets
  open_inputs TEXT NOT NULL DEFAULT '[]', -- JSON: what a maintainer allowed for this commit of a preview
  allowed_access TEXT, -- JSON of the secrets, hosts and private inputs of "Allow preview data", for this commit. NULL: nothing
  lacked_hosts TEXT NOT NULL DEFAULT '[]', -- JSON: the hosts of the app that production didn't have when it went online
```

| 9A has | For an app |
| --- | --- |
| `nar_id` | the asset with the compressed closure |
| `store_path` | the package |
| `spa` | 0 |
| `shelter_site_nars.files` | `{}` |
| `Content::Files` | next to it `Content::App { deployment, nar_id, app }` |

`is_unchanged`, `settle` and `is_as_trunk` compare `app` too, so a new port alone is a change. A new deployment of the same commit keeps what a maintainer allowed for it, by **Show preview**, **Allow preview data** and **Publish anyway**.

There is no upgrade code. A database that already has 9A's tables needs this once, before the new server starts. The server adds the other new tables, columns and indexes itself.

```sql
ALTER TABLE site_deployments ADD COLUMN app TEXT; -- not if it already ran apps
ALTER TABLE site_deployments ADD COLUMN trusted_build INTEGER NOT NULL DEFAULT 0;
ALTER TABLE site_deployments ADD COLUMN open_inputs TEXT NOT NULL DEFAULT '[]';
ALTER TABLE site_deployments ADD COLUMN allowed_access TEXT;
ALTER TABLE site_deployments ADD COLUMN lacked_hosts TEXT NOT NULL DEFAULT '[]';
```

## Previews and private inputs

As in 9A. What a preview gets of the project's secrets is [below](#3-secrets-and-hosts). A preview starts only when it is online, so an outsider's commit runs after "Show preview" and not before. A private input that not everyone may read keeps the app from everyone. Although the closure isn't served, the program can print what is in it.

## Settings, texts, API and CLI

"Production" and "Previews" switch apps as well. The only new controls are **Secrets of the app** and **Hosts of the app**.

| Place | Text |
| --- | --- |
| Card **Site**, next to the address | Running · Starting · Asleep · Doesn't start |
| Under it, if it doesn't start | the reason, for those who may read the log |
| Buttons | "Log", and for maintainers "Restart" |
| Proposal header | "Preview" as today, and "Log" |

| Error | Text |
| --- | --- |
| Both tables | `shelter.toml`: use `site` or `app`, not both. |
| Option missing | This server runs no apps. |
| Other system | This server runs apps for `x86_64-linux`, not for `aarch64-linux`. |
| No program | The package `web` has no `bin/web`. Or: `bin/web` of the package `web` is not executable. |
| Broken closure | The app can't be read: … |
| Too large | The app and what it needs have 734 MiB. The limit is 512 MiB. |
| Ended early | The program ended with code 1 before it answered. |
| Killed | The program was killed. It may have used more than 512 MiB. |
| No port | Nothing answered on port 8080 within 90 seconds. |
| Health | `/healthz` answered `500`. |
| Shelter's own fault | Shelter could not start the app. (The details are in the server's log.) |

| Route | For |
| --- | --- |
| `GET …/sites` | also `app`, for production and for each preview: state, reason, since when, and whether the caller may read its log |
| `GET …/sites/log` with `?proposal=7` or `?deployment=12` | those who may read it, as `text/plain` |
| `POST …/sites/restart` with `{ "proposal": 7 }` or `{}` | maintainers. Stops the app and ends its pause; the next request starts it |

```
shl site status                      # with the state of the app
shl site log [--preview 7 | DEPLOYMENT]
shl site restart [--preview 7]
```

## Slices

Each one can land by itself. Without the option nothing changes for a project. No slice needs a change in Playpen.

### 1. From the commit to a stored closure

* `crates/shelter-proto/src/runner.rs`, `crates/shelter-effects/src/nix.rs`, `crates/shelter-runner`, `ci_runner_files.rs`: `SiteBuild::closure`, the new names, protocol 7.
* `sites.rs`: `[app]`, the column, the comparisons. `cache_storage.rs`: `put_app`. `site_apps.rs`: the option and the check of the closure. `main.rs`.
* **Check:** the table of texts for `shelter.toml`. With `FakeVm`: a push stores a closure; a new port alone deploys; a missing program, a tar with a wrong hash, one over 512 MiB, and another system fail with their text while the old deployment stays; an untrusted runner can't send one for trunk; without the option there is the one text, and `[site]` works as before.

### 2. One app in a real VM

* `crates/shelter-effects/src/app.rs`: `AppRuntime`, and the trait `AppVm` (`connect`, `next_output`, `stop`) for a fake one. `nix_cache.rs`: `Bundle::write_cache`.
* `flake.nix`: `test-app`, a small Rust server that prints its environment and user, streams, echoes a WebSocket, exits, and hangs. The tests get it through `SHELTER_TEST_APP`, like the image.
* **Check** in `crates/shelter-effects/tests/vm.rs`: it answers; user 1000, a home that it can write, `PORT`, no other variable; no way to the host's `localhost`; `SIGTERM` arrives; a killed VM leaves no file. Then **measure** and write down: unpack, boot, import and first answer for closures of 40, 200 and 500 MiB, and the memory of an idle app. If 200 MiB take more than 5 seconds, look at the largest part before slice 3, for example by keeping the unpacked directory.

### 3. Starts, stops and places

* `site_apps.rs`: the states, places, pauses, the query every 5 seconds, the log. `sites.rs`: the try in `ingest`. `main.rs`: the runtime, the sum of memory.
* **Check** with a fake `AppVm` and paused time: 50 requests at once give one start; a start goes on without its visitor; idle, deploy, rollback, closed proposal, deleted project and hosting off stop it; the pauses grow and end; the rules for places, each one; a start that fails before going online leaves the old deployment; the server stops in time with a running app.

### 4. The proxy

* `site_proxy.rs`, `site_listener.rs` (the body, which it drops today, and the order of checks), `Cargo.toml`.
* `docs/operations.md`, in three places: what this plan says under [What the proxy has to do](#what-the-proxy-has-to-do) and nginx.
* **Check** in `src/tests/site_proxy.rs`: a raw TCP client on one side and a raw server on the other, so that bytes count. Both tables of headers, each row. `Content-Length` with `Transfer-Encoding`, two lengths, `Connection: cookie, x-forwarded-for`, `Upgrade: h2c`, `Expect` with a refused and an allowed request, a `101` that nobody asked for, a head without end. A stream shows its first piece before its last one is made, both ways. A WebSocket works, ends when its reader loses the role, and is refused for a foreign `Origin`. Who may not open the app starts nothing. Then one run each with the documented Caddy and nginx files: a WebSocket, a stream of events, an upload of 50 MiB.

### 5. Log, controls and docs

* `sites.rs`, `rest.rs`, `flake-site.tsx`, `site-preview.tsx`, `crates/shelter-cli/src/site.rs`.
* `docs/operations.md` ("Apps", the option, the directory `playpen/apps/`), `README.md`, `docs/cli.md`, `docs/storage.md`, `agent-docs/README.md`, `agent-docs/database-schemas.md`.
* **Check:** who may read the log, for each kind of reader and with a private input; escape sequences in a terminal; restart ends a pause. Then one real push of an app on a development server, opened in a browser: start page, answer, log, restart, a broken push, rollback.

## Operations

* `playpen/apps/` in the data directory: `sandboxes/` with the disks of running apps, `files/` with their unpacked closures. A server that starts empties both. Up to 3 GiB for each place.
* No backup is needed for apps: they keep nothing.
* **Something runs wild:** a server admin switches hosting of the project off, which stops its apps within 20 seconds. To stop all apps, take the option away and restart.

## Steps 2 to 4

### 2. Sleep

* Pause after 60 seconds, resume with the next request. A pause saves CPU, not memory, so paused apps keep their place.
* There is no snapshot of a running app. It would hold its secrets and random state, and two copies would share the state of the program's own generator.
* The only snapshot is one with the closure imported, before the program starts. It works on x86-64 only, fits one image and CPU, and needs a mount with the same contents at the same place. While it is written, the memory limit of the VM rises by eight times its memory. A cold start must always work.
* Ships only if it is measurably faster than what slice 2 measured. Cold boot itself takes 160 to 190 ms (Playpen's README); the import is likely the larger part.

### 3. Secrets and hosts

Built: secrets, in `app_access.rs`, the lists of hosts, in `app_hosts.rs`, and the network, in `shelter_effects::app`. That needs `--apps-network`, off by default.

* `shelter.toml` names them, and the settings have a value for each environment, production and preview, in `project_app_secrets`. Nothing falls back from one to the other. Effects and input fetches keep `project_secrets`, so no query can mix them up.
* `take` is the only code that reads the values. It does so in the transaction that writes the audit log, so nothing starts without the row. A value is encrypted for its project, environment and name, so it is no good in another row.
* Production fails closed: without a value, also one that went after the try, the deployment fails, a rollback is refused, and an app that is online doesn't start. A preview starts without it, and its log says so.
* A preview gets secrets only if each push to its proposal so far came from someone who has a role now, and only if everyone may read all its inputs (`all_pushed`). Else a harmless push on top of an outsider's commits would give their program the values. An approval by **Show preview** gives none.
  * A push is a revision of the proposal. `proposal_revisions.actor_id` says who moved it, and `site_pushes` that someone with a role pushed the commit by hand. If nobody knows who it was, as when the bookmark moved while the proposal was closed, it was nobody.
  * An edit by the server, such as new pins, is no push of the one in whose name it is, as it can bring the commits of others. A merge of a part into trunk doesn't count: what stays was in the proposal, or on trunk. One into another bookmark does, as outsiders may have pushed there. The new commit itself gets nothing until someone with a role pushes.
  * Who opens a proposal of their own with an outsider's commits vouches for them.
* A preview gets secrets only if what it runs was built by the server itself or by a runner that is trusted with secrets, by the rule of production: what counts is the end of the job (`site_deployments.trusted_build`). A runner that loses the trust later changes nothing for what is online. A check by a trusted runner replaces an untrusted build of the same app, if that needs secrets. So does a commit that gets them, if the one that is online doesn't.
* **Allow preview data** gives them to one commit that gets none by itself. The maintainer sees the names of secrets and hosts, who pushed without a role, and the private inputs, all of which they have to be able to read. These secrets, hosts and inputs are stored by their IDs (`allowed_access`) and count, and no later ones: another secret, also one with the name of a deleted one, or another input that became private, needs another word. A replaced value keeps the ID, and so does a host that an admin allows private addresses for. So for a host, the word also says whether it had them. If what they saw changed, the answer is `409 stale_state`. It is for what is online, which may be older than the head, and for a head that waits. It never replaces a trusted builder. **Take back** changes the stamp, which stops the app. The audit log has a row for each name, for both.
* **Hosts.** `shelter.toml` has one list for both environments, `project_app_hosts` one for each.
  * An entry is an exact name or address in the form of `canonical_host_pattern`. Without a port it is for 80 and 443. An app gets a host only if the entry is the same text: nothing guesses that `x:443` is a part of `x`.
  * A maintainer may allow 80, 443 and the ports of databases (`DATABASE_PORTS`). Other ports, and private addresses, take a server admin. Each save is judged by who makes it alone, without a look at the entry that is there, so replacing one can't make more of it.
  * A name is not looked up when it is saved. That would promise nothing, as it can lead elsewhere when the app connects. So the connection has to refuse a private address, unless `allow_private` is set. Only an address, `localhost` and names below that are refused when they are saved.
  * No version goes online in production, by a deploy or a rollback, if neither environment has a host that it names. One that only previews have is no reason: it starts without, and its log says so. `put_online` stores which ones production lacked (`lacked_hosts`). A later start is refused only for a host that production has lost since, so what previews have can't take production offline. One that production has fails with "This server gives apps no network." without the option. `take` removes each host that it gives from `lacked_hosts`, as the app had it from then on.
* Each run has a stamp, the IDs and versions of the secrets that it got, and the IDs of its hosts with whether they may be private. The query every 5 seconds asks what the app would get now, and stops it if that is something else. So no change of a secret, host, role, ban or input needs code of its own.
* **Network.** `Network::None` without hosts, else Playpen's proxy with exactly the hosts that `take` gave. Each goes into `allow`, or into `allow_private_hosts` if it may be private, never `allow_private` for all.
  * At the connection, Playpen's rule for private addresses counts, not the one of `app_hosts.rs`. That one is stricter for NAT64 and 6to4, so a server behind NAT64 couldn't reach hosts that only have IPv4.
  * The server's own addresses, also public ones, and Azure's internal `168.63.129.16` are refused like private ones, unless an admin allowed the host with private addresses. Each start reads them from the interfaces and gives them to the proxy as `deny_addresses`, which counts for whatever name leads there. A public address that a cloud translates is on no interface, so the server can't know it.
  * **Tunnels.** Each host with a port other than 80 and 443 is one of Playpen's `SandboxSetup::tunnels` (`Reachable::tunnel`), so that ordinary clients reach it by its name. It allows nothing: the proxy decides as for any other connection. `localhost` gets none, as that is the VM. An app has 16 hosts at most, so far fewer tunnels than the 64 that Playpen takes.
  * Some clients, such as Ruby's `Net::HTTP`, take no proxy for a name that leads to 127.x. So a name with a tunnel also gets one for each of its ports of the web. The proxy adds HTTP secrets and refuses addresses there as for any other connection.
  * Playpen derives a tunnel's address in the VM from the name alone, so two names can collide. It refuses such a setup (`Error::SameTunnelAddress`): the deployment fails and names both, or the app says it. Shelter doesn't look for that before, as the hash is Playpen's.
  * With a tunnel, a silent connection lasts an hour, whatever the port: managed databases often have ports of their own.
  * An HTTP secret gets a rule for each host of the app that its own patterns cover (`Token::destinations`), never for port 80 or one of a database. A rule makes the proxy open the program's TLS there, so no other protocol works on that port.
  * The variable `A_FILE` belongs to the file `A`, so an HTTP secret of that name is refused when either is saved.
  * The log gets each refused host once. The program picks that name, so the line goes through a mask of its own, in lower case, as the proxy writes names so.
  * The uses go to the audit log every minute and after the end, as `app_use`, one row for each day, commit, environment, secret and host. A task does that, so that a cancelled start can't count twice.
  * **Memory.** The proxy runs in the server, outside the cgroup of the app. With 256 connections to the host of an HTTP secret it took 170 MiB (`PROXY_MIB`), which the sum at the start counts for each place. Plain `http://` requests took about 120 MiB, and tunnels 5 MiB. Nothing limits the processors that it takes.
* The secrets of each environment have at most 16 KiB, checked when they are saved. A mask takes up to 300 bytes of the server's memory for each, so at most 5 MiB for each app that runs. One with hosts has a second mask for their names. The place of an app doesn't count them.

Next:

* No limit of bytes or new connections per second. That needs Playpen, too.
* Nothing here yet for SQL Server, PgBouncer and Redis Cluster but the rules above: nobody has tried them.

### 4. `/data`

* A virtio-fs share that only root in the guest can write. The programs of step 1 are not root. So an app with `/data` either runs as root, or Playpen has to map users first (`docs/DESIGN.md`, "Not done yet"). PostgreSQL refuses to run as root. SQLite needs a test with a killed VM before anyone is promised anything.
* One directory for each production environment, on the local disk also with S3, one writer. In `ProjectFiles`, so that it goes with the project, after the app stopped.
* No new version can be tried while the old one has the directory. A deploy stops the old VM, starts the new one, and goes back if that isn't healthy. A rollback doesn't undo changes to the data.
* Virtio-fs has no quota. That needs one of the host's file system, or a second disk in Playpen.

## Risks that stay

* **Isolation.** Unknown code runs for days instead of minutes, and gets input from strangers.
* **Memory** has no common budget with CI. If the host runs out, the kernel picks what dies.
* **Waking.** Anyone can wake an app that everyone may open, also a crawler. Places and starts are limited, but busy previews can keep others waiting.
* **Neighbouring previews** of apps with accounts of their own: `SameSite` doesn't separate previews, so an app has to check `Origin` itself.
* **Bad content.** An app can answer each visitor differently, so a reviewer may not see what others get.
* **Logs** can hold what visitors sent, and everyone with a role can read them.
* **A cold start** hits the first visitor after 15 quiet minutes, after each deploy, and after each restart of the server.

## Left out of step 1

Any network of the app, `/data`, sizes chosen by the project, several copies of an app, apps that run without requests or on a schedule, checks of health after the start, a warm start at a deploy, remote runners that run apps, a header that names the reader, API tokens for private apps, gRPC and WebSockets over HTTP/2, pooled connections, static files next to an app, `shl site log --follow`, metrics, logs on disk.

## Decisions

| Topic | Decision |
| --- | --- |
| Sleep in production | Yes. The first visitor after 15 quiet minutes waits for a cold start. There is no "always on". |
| Previews of public projects | People without an account may wake them, as they may open a site preview, within half of the places and two for each project. |
| Size of an app | 512 MiB for all. A size set by a server admin can follow. |
| Next step | Secrets and hosts (3), as apps without a network can do little. Sleep (2) comes last. |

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
