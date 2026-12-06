# Running Shelter in production

Setting up, building and configuring the server is in the
[README](../README.md); web sign-in is in
[agent-docs/authentication.md](../agent-docs/authentication.md). This page
covers access control, heavy read traffic, upgrades and removing pushed
secrets.

## Access control

The web UI requires a GitHub sign-in by an invited user. The other endpoints
don't check credentials yet:

| Endpoints | Access today |
| --- | --- |
| Web pages and RPCs | Signed-in users only |
| Protocol, `/api/shelter/v1/…` | Anyone who reaches the server can read, push, edit, move and delete every project |
| Read-only Git Smart HTTP, `/{owner}/{name}.git/…` and `/{owner}/{name}/info/refs` | Anyone who reaches the server can clone every project |

Until the server checks the CLI's credentials (specification §11, item 1),
run it on a trusted network such as a VPN or a tailnet, or put a reverse
proxy in front that terminates TLS and authenticates the protocol and Git
paths. Don't put the whole site behind the proxy's authentication: the web
UI and its GitHub callback (`/sign-in/github/callback`) need to stay
reachable for browsers.

Project settings are available to server admins, the project owner, and
active project admins and maintainers. The Trunk rules page saves policy
preferences; saving them does not restrict CLI pushes or web merges.
Deleting from the web schedules permanent deletion in seven days. A
maintainer can cancel it in the Danger zone before the deadline. This
does not change the CLI deletion command, which is immediate.

The `shl` CLI sends credentials such a proxy can check. Users store them once
per server (see [cli.md](cli.md#credentials)):

```sh
shl auth login https://shelter.example.com                  # bearer token
shl auth login https://shelter.example.com --username alice # basic auth
```

Every request to that server then carries `Authorization: Bearer …` or
`Authorization: Basic …`. `SHELTER_TOKEN` overrides the stored credential
with a bearer token, which suits CI.

Shelter itself checks bearer tokens: a POST with a token that is not one of
its API tokens fails with `401`, so a proxy that checks bearer tokens of its
own conflicts with it. Basic credentials pass through to Shelter unchecked.
Issue a user's token on the server host (the user must have signed in on the
web once):

```sh
shelter-server token create --user <github-login> [--name laptop]  # prints it once
shelter-server token list --user <github-login>
shelter-server token revoke --user <github-login> <key>
```

Example Caddy config with TLS, and basic auth on the protocol and Git paths
only:

```text
shelter.example.com {
    @vcs path /api/shelter/* */info/refs */git-upload-pack
    basic_auth @vcs {
        alice $2a$14$…          # caddy hash-password
    }
    reverse_proxy 127.0.0.1:7070
}
```

The proxy decides who may reach those paths at all. Every authenticated user
can then read, push, edit, move and delete every project, and
`shl project log` shows the client-reported `client` field, not the proxy's
user name. To keep project moves and deletes away from most users, let the
proxy refuse `PATCH` and `DELETE` requests to `/api/shelter/v1/projects/…`
for them.

Project URLs may include a path prefix
(`https://example.com/vcs/alice/project`) if the proxy mounts the server
under one. The CLI finds the prefix by probing `/api/shelter/v1/info`.

## Crawlers, CI and heavy read traffic

Read requests never make the server compress anything, so their cost is
proportional to the bytes served (see [storage.md](storage.md)). On top of
that:

* **Clones are redirects to immutable snapshots.** A full clone gets
  `303 See Other` to `…/clones/{hash}`, a content-addressed response marked
  `immutable`. Behind a CDN, thousands of CI jobs or scrapers cloning the
  same project cost the server one lookup each, or nothing when the CDN
  answers. Git clones over Smart HTTP have their own cached snapshots.
* **Listing projects is cheap.** `GET /api/shelter/v1/projects` reads one row
  per listed project, pages through at most 1000 at a time, and loads
  nothing into memory.
* **Objects are immutable URLs.** `GET …/objects/{kind}/{id}` responses
  carry `Cache-Control: public, max-age=31536000, immutable` and an `ETag`,
  and are sent zstd-compressed as stored to clients that accept it. Put a
  CDN or caching proxy in front and repeated object reads never reach the
  server.
* **The web UI is behind sign-in.** Generic crawlers can't reach its pages.
  Costly views (blame, per-path history, archives) should stay cached or
  precomputed even so, and a public deployment belongs behind rate limiting
  or a proof-of-work gate such as Anubis.
* **Rate limiting** per client IP belongs in the reverse proxy, e.g. Caddy's
  `rate_limit` or nginx `limit_req`.

## Upgrades

Upgrade every process that uses a data directory at once: stop the serving
processes and any `shelter-server prune`, `unpin` or `token` jobs (cron
included), install the new binary, start again. Rolling upgrades are not
supported. An older binary reads newer operations without the fields it
doesn't know, such as proposal refs, and its next write (a push, compaction
or prune) would drop them for good. See [storage.md](storage.md#records).

## Removing a pushed secret

Force-push the refs that reach it away, then run
`shelter-server prune <project>`. If the commit was pinned for proposal
history (a proposal's old head, or an old position of an open proposal's
source or target bookmark), prune keeps it: release it first with
`shelter-server unpin --project <project> <commit-id>...`. See
[storage.md](storage.md#prune), including purging CDN caches.
