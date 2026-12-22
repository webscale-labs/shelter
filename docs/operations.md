# Running Shelter in production

Setting up, building and configuring the server is in the
[README](../README.md); web sign-in is in
[agent-docs/authentication.md](../agent-docs/authentication.md). This page
covers access control, heavy read traffic, upgrades and removing pushed
secrets.

## Access control

Every endpoint checks the caller:

| Endpoints | Access |
| --- | --- |
| Web pages and RPCs | Signed-in users (GitHub sign-in by an invited user); the overview, code, changes, and releases of public projects are open to everyone |
| Protocol, `/api/shelter/v1/…` | An API token of an active user; `info` and reads of public projects need none |
| Read-only Git Smart HTTP, `/{owner}/{name}.git/…` and `/{owner}/{name}/info/refs` | An API token as the HTTP Basic password (or `Bearer`); public projects need none |

Requests without a token run at most 16 at a time, apart from those of users;
more answer `503` with `Retry-After`. Limit the rate per address at the reverse
proxy as well.

Within the protocol, any authenticated user who may see a project may read it,
upload packs, and push bookmarks and tags other than a project's default bookmark and the bookmarks of
its wiki that a release pins. Creating a
project needs the path's owner segment to be the caller's username (or a
server admin); editing, moving and deleting need a project maintainer (server
admin, owner, or accepted `admin`/`maintainer` collaborator). Direct pushes
that create, move or delete the default bookmark follow the project's Trunk
rules page: they need "moved by admin push" and a project admin (server admin,
owner, or accepted `admin` collaborator), else `403 forbidden`; when they move
it, the landing commits must also be signed (when "changes signed" is on) and
free of conflicts (when "no conflicts" is on), else `409 unsigned_commits` or
`409 trunk_rule` (specification §5.11.6b). Signed means with a registered key
of an active user or, unless the project accepts user keys only, [by Shelter
itself](#commit-signing-key). Merges through proposals
follow the proposal merge gates. Only a project admin can change which
bookmark is the default (trunk bookmark) or the Trunk rules, from the web
settings or a protocol `PATCH`; maintainers see them read-only.

Project settings are available to server admins, the project owner, and
active project admins and maintainers. Deleting from the web schedules
permanent deletion in seven days. A maintainer can cancel it in the Danger
zone before the deadline. This does not change the CLI deletion command,
which is immediate. Either way, the project's subprojects, such as its wiki,
are deleted with it.

A wiki has the owner, collaborators and Trunk rules of its project, and none of
its own. Change them in the project; they apply to the wiki at once. A wiki
never requires checks, and the server runs no sandbox jobs for it. A bookmark of
the wiki that a release shows (its wiki version) takes direct pushes only under
the same Trunk rules, and nobody can delete it until no release shows it.

A project maintainer sets the wiki up on the project's Wiki tab, which writes
its first page. If the project accepts signatures of users only, the wiki starts
without a page, and the tab shows how a project admin pushes the first one. The
project's settings page has a section for the wiki: its description, its trunk
bookmark, and its deletion, which waits seven days like that of a project.

Everyone who can read the project can edit wiki pages on the web, as a proposal.
Project admins can also commit to a bookmark directly, if the project lets them
move trunk with a push. Each edit is one commit, which Shelter signs for the
user, so a project that accepts signatures of users only has no web editor.

### API tokens

An API token is a random 256-bit secret; the server keeps only its SHA-256
hash, with the user's token version, so a ban (or a password reset) ends all
of the user's tokens, as do their 90-day expiry and revocation. Users get one
by signing in from the CLI (the device authorization grant: the CLI shows a
code to confirm at `/device` in a signed-in browser), from the web UI, or
from an operator on the server host (the user must have signed in on the web
once):

```sh
shelter-server token create --user <github-login> [--name laptop]  # prints it once
shelter-server token list --user <github-login>
shelter-server token revoke --user <github-login> <key>
```

The CLI stores the token per server (see [cli.md](cli.md#credentials)) and
sends `Authorization: Bearer …` on every request. `SHELTER_TOKEN` overrides
the stored credential, which suits CI.

Plain `git` sends the token as the HTTP Basic password; the user name is
ignored. Without credentials, a project that isn't public answers `401` with
`WWW-Authenticate: Basic realm="Shelter"`, so `git` asks its credential
helper:

```sh
git clone https://shelter.example.com/alice/project.git   # user: anything, password: the token
```

Shelter checks the `Authorization` header itself, so a reverse proxy in front
must pass it through unchanged and must not demand credentials of its own on
these paths. Terminate TLS at the proxy: tokens travel in every request.

Project URLs may include a path prefix
(`https://example.com/vcs/alice/project`) if the proxy mounts the server
under one. The CLI finds the prefix by probing `/api/shelter/v1/info`, which
needs a token too.

### Commit signing key

Shelter signs the commits it writes for users (the first commit of a new
project or wiki, edits of wiki pages on the web, and signed changes that a merge
rebases or squashes) with the ed25519 key in `commit-signing.key` in the data directory, created on the
first start. Back the file up with the database, and keep it secret: whoever
has it can sign commits that verify with Shelter's public key. The server
doesn't start with a key that was replaced before, or that a user registered
as their own.

Shelter's signature counts only as long as the people whose work the commit is
do: those who signed the commits it replaced keep their key registered, and
none of them is banned. For a commit that Shelter wrote itself, this is the
user it was written for. So banning someone, or removing a leaked key, also
reaches their commits that a merge has rewritten. Commits already on trunk
stay there and block nothing.

The database records whose work each commit is, per project. A commit that
Shelter signed but has no record of counts as unverified. **Deleting a project
deletes its records**: a commit that was rewritten there and proposed to
another project has to be signed again by a user.

To replace the key, stop the server, run one of these with the server's data
directory, and start it again:

```sh
shelter-server signing-key rotate --data /path/to/data            # old signatures stay valid
shelter-server signing-key rotate --revoke --data /path/to/data   # after a leak: they no longer count
```

`--data` goes after `signing-key`. Without it the commands use `SHELTER_DATA`,
else `./shelter-data`. They print the directory and the keys they retired or
revoked, and fail when no server has used the directory. A server that still
runs with a replaced key refuses to merge, and to create a project with a
first commit, until it is restarted.

`signing-key list` prints the current and the replaced keys, and
`signing-key revoke SHA256:…` revokes one that was replaced before.

If `rotate --revoke` fails, the old key is not revoked yet:

* Before you start the server, run it again until it succeeds. It prints
  `Revoked` with the old key.
* If the server has started since, that retired the old key, and its log names
  it. Find it with `signing-key list` and revoke it with
  `signing-key revoke SHA256:…`. Running `rotate --revoke` again would revoke
  only the key in use now.

The same happens when `commit-signing.key` is lost: the next start creates a
new key and retires the lost one, which you can then revoke.

The public keys that aren't revoked are an `allowed_signers` file for
checking the commits with Git or jj:

```sh
curl -H "Authorization: Bearer $SHELTER_TOKEN" \
  https://shelter.example.com/api/v1/server-signing-keys > shelter-signers
git -c gpg.ssh.allowedSignersFile=shelter-signers verify-commit <commit>
```

## Limits of a push

A push is refused, with `400` and a message that names the commit and what is
wrong with it, if it adds more than

| What | Limit | Error code |
| --- | --- | --- |
| Folders nested in each other | 512 | `tree_too_deep` |
| A path, in bytes | 4,096 | `path_too_long` |
| Parents of one commit | 1,000 | `too_many_parents` |
| Sides of the conflicts in one commit | 1,000 | `too_many_sides` |

All are fixed, and far beyond what real projects have. Deeper trees and longer
paths don't work in every client
([details](protocol/specification.md#615-folder-and-path-limits)). The work to
merge many parents or to show a conflict of many sides grows with the square of
their number, so one commit with some thousand would keep the server busy for
many seconds
([details](protocol/specification.md#616-parent-and-conflict-limits)). The limits
hold for every way into a project: `shl push` (which already stops before it
sends anything), uploads, proposals, merges, and edits on the web. Git over HTTP
is read-only. A refused push changes nothing, and the server drops its packs.

A project that has a deeper tree from an older version of the server keeps
working. It can be cloned, pruned, and pushed to, as long as a push doesn't
move the tree further down. Pages that would have to read the tree past the limit
show an error. To get rid of it, delete the folder in a commit.

A commit with more parents or sides from an older version keeps working too, as
slowly as before, and pushes on top of it are accepted.

## Wiki search

The server has no search index for wikis. The first search in a version of a
wiki reads its pages, and the server keeps their text in memory for the next
searches. These limits are fixed:

| Limit | Value | Beyond it |
| --- | --- | --- |
| Pages of a version | 2,000 | Not searched |
| Size of a page | 1 MiB | Found by name only |
| Size of all pages of a version | 16 MiB | The rest is found by name only |
| Time to read them | 5 seconds | The rest is found by name only until the next search, which reads on |
| Kept text, for all projects | 128 MiB | The texts that were not searched for the longest time go |

The results tell readers when one of the first four cut a search short. The kept
text comes on top of `--cache-mib`. Text takes a little more than twice the size
of its files there. The server reads at most four wikis at once, and the text of
each can take up to 64 MiB more until it is read. A restart drops all of it.

## Crawlers, CI and heavy read traffic

Read requests never make the server compress anything, so their cost is
proportional to the bytes served (see [storage.md](storage.md)). On top of
that:

* **Clones are redirects to immutable snapshots.** A full clone gets
  `303 See Other` to `…/clones/{hash}`, a content-addressed response built
  once per ref state, so thousands of CI jobs cloning the same project cost
  the server one lookup and a copy of stored bytes each. Git clones over
  Smart HTTP have their own cached snapshots.
* **Listing projects is cheap.** `GET /api/shelter/v1/projects` reads one row
  per listed project, and per project it leaves out because the caller may
  not read it, pages through at most 1000 at a time, and loads nothing into
  memory.
* **Objects are immutable URLs.** `GET …/objects/{kind}/{id}` responses
  carry `Cache-Control: private, max-age=31536000, immutable` and an `ETag`,
  and are sent zstd-compressed as stored to clients that accept it. Every
  request needs an API token, so they are `private`: a CDN or caching proxy
  must not store them.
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
[storage.md](storage.md#prune).
