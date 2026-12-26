# Running Shelter in production

Setting up, building and configuring the server is in the
[README](../README.md); web sign-in is in
[agent-docs/authentication.md](../agent-docs/authentication.md). This page
covers access control, sandbox CI, heavy read traffic, upgrades and removing
pushed secrets.

## Access control

Every endpoint checks the caller:

| Endpoints | Access |
| --- | --- |
| Web pages and RPCs | Signed-in users (GitHub sign-in by an invited user); the home page and most pages of public projects are open to everyone |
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
active project admins and maintainers. Deleting a project, in its Danger zone
or with `shl project delete`, schedules its permanent deletion in seven days.
A maintainer can cancel it before the deadline in either place. Nothing deletes
a project at once. The project's subprojects, such as its wiki, are deleted with
it.

Every collaborator can leave a project from the menu of its header ("Leave
project…"), except its owner. Whoever leaves or is
removed is unassigned from the open issues of the project and its wiki, and
can't open the project any more while it is private.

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

## Limits of merges

To show the changes of a merge commit, to list the commits that change a path, or
to rebase a proposal, the server first merges the parents of a commit. A
history can be made so that this takes minutes or many gigabytes, for example
with merges that cross each other over and over. So the server counts the
work, and stops at these limits:

| What | Limit | Most in real projects |
| --- | --- | --- |
| Versions of the tree in one merge | 4,000 | 5 |
| Steps through the history to find them | 10 million | 1,881 |
| All versions of one file or folder in one merge | 64 MiB | 3.3 MiB |
| All files read for one merge | 256 MiB | 18.2 MiB |
| Memory of the folders of one merge or diff, with the paths of their entries | 256 MiB | |
| Memory to compare the lines of one file | 256 MiB | |
| Steps to compare the lines of one file | 2 billion | 7.7 million |

They are fixed. The last column is the most that any merge took in six
repositories with 575 merges among 11,774 commits.

A conflict counts with each of its sides: its entries times its sides may take
256 MiB. So a commit whose conflict has hundreds of sides in thousands of files
isn't shown either. A result
within the limits is the same as that of `jj`. Beyond them:

* The page of the commit or the proposal shows everything but the diff, and says
  that it is too complex to compare here, with the `jj` command that shows
  it in a clone. The REST API answers `422 too_complex`.
* The history of a path lists such a merge if its version differs from that of
  each parent, as `git log` does.
* A single file whose lines take too long to compare is "too large to show", and
  the rest of the diff is there.
* A proposal with such a merge can't be merged on the server if that means to
  rebase it. The merge card says so. Other proposals are not affected.

A diff carries up to 8 MiB of patches; the files after that only have their
counts. `fork_point()` and `merge_point()` take up to 100 commits.

Merges and diffs that hold more than 32 MiB wait for each other: three run at
once, in all projects together, and at most two of one project. One that waits
longer than 5 seconds answers `503 merges_busy` with `Retry-After`.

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

## Sandbox CI

With `--ci-vmm` and `--ci-image`, the server evaluates flakes and runs their
checks in virtual machines, one job at a time. It needs x86-64 Linux, access
to `/dev/kvm`, and unprivileged user namespaces. The README says how to build
the two.

Builds and checks run in Nix's own sandbox inside the virtual machine. A
derivation sees only the inputs it declares, so a flake that reads undeclared
files, such as tools in `/bin` or other store paths, fails even if it passes on a
computer where the Nix sandbox is off.

### Evaluation cost

Shelter evaluates each new tip of a proposal, after the checks that wait. The
**Nix impact** card on its Checks tab then compares the outputs with those of
the default bookmark, and what evaluating them cost: the memory Nix allocated,
and its thunks and function calls. These counts depend on the code, not on how
busy the server is. The comparison is only information and never blocks a merge. It
is missing if an output of either revision fails to evaluate, or if the guest
image changed in between; the next push to the default bookmark brings it back
for proposals pushed after that.

### Test results

A check can write its test results into `test-results/` in any of its outputs,
as JUnit XML (`*.xml`) or [CTRF](https://ctrf.io) JSON (`*.json`). The Checks
tab of a proposal then shows them above the log: a count for each status, the
failed tests with their messages, and the others on demand.

Nix keeps no output of a build that fails. A check whose tests fail must
therefore still succeed in Nix, and write the file `nix-support/failed` to
count as failed, as on Hydra. Its content doesn't matter. Without that file the
check passes, whatever its results say.

```nix
checks.x86_64-linux.unit = pkgs.runCommand "unit" { nativeBuildInputs = [ pkgs.python3Packages.pytest ]; } ''
  mkdir -p $out/test-results $out/nix-support
  pytest --color=no -p no:cacheprovider --junitxml=$out/test-results/unit.xml ${./tests} ||
    touch $out/nix-support/failed
'';
```

Turn colors off in the test runner if it writes them into its results, as pytest
does. cargo-nextest leaves tests with `#[ignore]` out of its file, so they don't
show as skipped.

Only files directly in `test-results/` count. For each run, Shelter keeps up to
2,000 tests in at most 256 KiB, with up to 256 bytes of each name, suite and
file path, 1 KiB of each message and 4 KiB of each failure text. Passed tests
are left out first, then skipped ones, and only then are the texts of failures
shortened; the counts still include every test. Results that cannot be read
leave a line in the log. Playpen's
[docs/NIX_CI.md](https://github.com/webscale-labs/playpen/blob/master/docs/NIX_CI.md)
describes the formats and limits in full.

### Limits

| Option | Default | Limits |
| --- | --- | --- |
| `--ci-cpus` | 2 (1 to 16) | Virtual CPUs of a virtual machine |
| `--ci-memory-mib` | 4096 (at least 512) | Its memory |
| `--ci-check-timeout-secs` | 300 | The builds and checks of one job. Fetching, evaluating and publishing have limits of their own |
| `--ci-cgroup` | `off` | Where each virtual machine gets a cgroup: `off`, `self`, or a path |

A job runs one large virtual machine, and while that one waits for downloads,
a second one of the same size that fetches them. Leave room for both next to
the server.

### Cgroups

Set `--ci-cgroup` in production; the server logs a warning when CI runs
without. Each virtual machine then gets a cgroup that limits its memory
(including what the machine itself needs on the host), CPU time and process
count. If it uses too much, the kernel kills that virtual machine and only its
job fails. Without cgroups, a host that runs out of memory may kill the server
instead.

`self` puts these cgroups in the server's own, which must be delegated to it.
With systemd:

```ini
[Service]
Delegate=yes
Environment=SHELTER_CI_CGROUP=self
```

At its start, the server moves every process of its cgroup into a child named
`harness`, since a cgroup can't hold both processes and limited children. Under
systemd this changes little: stopping and restarting the unit still ends all of
its processes, the journal still files their output under the unit, and
`MemoryMax=` and `CPUQuota=` of the unit still cover the server and the virtual
machines together. Keep these in mind:

* Don't set `DelegateSubgroup=`. The server then starts in a cgroup without
  controllers, and the virtual machines get no limits.
* Leave `KillMode=` and `OOMPolicy=` at their defaults. With
  `OOMPolicy=stop`, one virtual machine that runs out of memory stops the
  whole unit; with `Delegate=yes` the default is `continue`.
* Give the server a unit or scope of its own. `self` moves everything in the
  cgroup, so from a terminal it would move the shell and all that runs in it.
  To try it, use
  `systemd-run --user --scope -p Delegate=yes npm start`.
* Don't use `self` with `npm run dev`, whose parent process outlives the server
  it restarts: each restart would nest one cgroup deeper.

A path, such as `/sys/fs/cgroup/shelter.slice/ci`, names an existing cgroup
that the server's user may write to. The kernel only lets that user move a
process when it may also write to `cgroup.procs` of the closest cgroup that
contains both places, so the server has to run inside the same delegated tree.

### Caches and disk use

CI keeps its files in `playpen/` in the data directory, on the local disk also
with S3 storage:

| Directory | Holds | Limit |
| --- | --- | --- |
| `build-cache/<project ID>/` | What a project's trunk jobs built, with what it needs at run time | `--ci-build-cache-mib` (20480), for all projects together |
| `public-cache/` | Public dependencies that jobs of any project downloaded | `--ci-public-cache-mib` (20480) |
| `dependency-bundles/` | Sources of flake inputs | 8 GiB |

The server brings the first two below their limits between jobs, removing the
least recently used entries first, so a job can exceed a limit until it ends.
When the build caches need more than theirs, the projects with the largest ones
give way. A limit of 0 turns that cache off. Each cache also holds at most
32,768 entries and 32 MiB of metadata. That limit applies at once, so a job that
adds to a full cache removes the least recently used entries. A running job does
not fail because of it: if something it wanted to reuse is gone, it downloads or
builds it again. All three are caches: with the server stopped, you may delete
them, and later jobs take longer once.

On top of the limits, leave room for the files of the running job:

* A disk of up to 16 GiB for each virtual machine, so 32 GiB while a second one
  fetches dependencies. The files are sparse and take what the job writes.
* Up to 8 GiB while the server stores downloads or a trunk job's builds: an
  archive of up to 4 GiB, and its unpacked copy.
* Up to 2 GiB while it publishes the packages of a trunk job.

The project's [Nix binary cache](../agent-docs/nix-cache.md) is separate. It
holds the packages that passing trunk jobs publish for users, it is stored with
the pack files, and nothing removes its entries while the project exists.

### After a bad trunk commit

Proposal jobs read their project's build cache but never write to it. A trunk
job saves what it built, also when its checks fail, and later jobs of the
project use it without building it again. So a malicious or broken trunk commit
can leave a bad build that affects the project's later jobs, though never
another project's.

1. Keep others from moving trunk until step 4, and don't push the fix yet: its
   job would use the bad builds.
2. Wait until the bad commit's job has finished, and every trunk job after it.
   The Flake page of a commit shows its job.
3. Clear the cache. The server may keep running.

   ```sh
   shelter-server clear-build-cache alice/project --data /path/to/data
   ```

   The command refuses while the project has queued or running trunk jobs,
   since those would save builds again. Such jobs run only while a server with
   sandbox CI does, and one that crashed runs them again after its next start.
   The command can't stop a job that is queued while it runs: if trunk moved
   meanwhile, wait for that job and clear the cache again.
4. Push the fix or the revert. Its job starts from the empty cache.

Then distrust what the project's [Nix binary
cache](../agent-docs/nix-cache.md) got in the meantime. Every trunk job that
passed between the bad commit and step 3 published signed packages, and any of
them may be built from bad entries, not only the bad commit's own. Clearing the
build cache doesn't take them back, and a new commit doesn't replace them: a
store path keeps its first entry until the project is deleted. Tell the users
of that cache which packages not to use, and make sure that the fix gives them
new store paths, for example with a new version.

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
  and are sent zstd-compressed as stored to clients that accept it. Without
  credentials, which works for public projects only, they are `public` with
  `s-maxage=60`, so a CDN may keep them for a minute at a time.
* **Pages of visitors are cached.** The server keeps the pages that it renders
  for people without an account in memory (up to 64 MiB), until the project
  changes or for 60 seconds, and renders each once however many ask for it.
  Pages of signed-in users render anew, except for the ones that a CDN may keep.
* **A CDN or caching proxy** in front can keep the pages of public projects, also for signed-in users, whose browsers add what
  is theirs. Those pages and the public downloads say so with
  `Cache-Control: public` and `s-maxage=60`. Everything else is `private`. So
  the CDN needs no rule about cookies, but it must follow these headers, and
  key on the whole URL with its query.

  Cloudflare doesn't cache pages by default. Add a Cache Rule for the whole
  host with **Eligible for cache**, and the edge TTL **Use cache-control header
  if present, bypass cache if not**. Leave the browser TTL on **Respect origin
  TTL**.

  After a project becomes private, the CDN can still show its pages for up to a
  minute. Purge it to close them at once.
* **Most of the web UI is behind sign-in.** Without an account, only the home
  page and most pages of public projects open. Costly views (blame, per-path
  history, search, archives) need an account. A public deployment still belongs
  behind rate limiting or a proof-of-work gate such as Anubis.
* **Rate limiting** per client IP belongs in the reverse proxy, e.g. Caddy's
  `rate_limit` or nginx `limit_req`.

## Upgrades

Upgrade every process that uses a data directory at once: stop the serving
processes and any `shelter-server prune`, `unpin` or `token` jobs (cron
included), install the new binary, start again. Rolling upgrades are not
supported. An older binary reads newer operations without the fields it
doesn't know, such as proposal refs, and its next write (a push, compaction
or prune) would drop them for good. See [storage.md](storage.md#records).

With sandbox CI, build the VMM and the guest image from the same checkout as the
new server, and set `--ci-vmm` and `--ci-image` to them before you start it. The
three change together: with an older image, the server refuses to start. A new
image starts with empty build caches, so the first jobs take longer.

## Removing a pushed secret

Force-push the refs that reach it away, then run
`shelter-server prune <project>`. If the commit was pinned for proposal
history (a proposal's old head, or an old position of an open proposal's
source or target bookmark), prune keeps it: release it first with
`shelter-server unpin --project <project> <commit-id>...`. See
[storage.md](storage.md#prune).
