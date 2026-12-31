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
upload packs, and push bookmarks and tags other than a project's default bookmark, its
[deploy bookmarks](#effects-and-deployments), and the bookmarks of its wiki that a release pins. Creating a
project needs the path's owner segment to be the caller's username (or a
server admin); editing, moving and deleting need a project maintainer (server
admin, owner, or accepted `admin`/`maintainer` collaborator). Direct pushes
that create, move or delete one of those follow the project's Trunk
rules page: they need "moved by admin push" and a project admin (server admin,
owner, or accepted `admin` collaborator), else `403 trunk_push_forbidden`; when they move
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
A maintainer can cancel it before the deadline in either place, and sees the date on
every page of the project. If whoever scheduled it is banned or no longer maintains the
project by then, the project stays. Nothing deletes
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

### Accounts, admins and bans

An account needs an invite, from the Contributors page or by its login in
`SHELTER_ADMIN_GITHUB_LOGINS`. The first GitHub account that signs in with a listed
login becomes a server admin, once. The login then belongs to that account's numeric GitHub
ID: whoever gets the login after a rename has no part in it.

Server admins ban people and choose other admins on the Contributors page. On
the server host:

```sh
shelter-server user list
shelter-server user ban <github-login>
shelter-server user unban <github-login>
shelter-server user admin <github-login>
shelter-server user unadmin <github-login>
shelter-server user release-login <github-login>
```

A ban ends the person's browser sessions, API tokens and CLI sign-ins, open live
pages, debug terminals and debug VMs, their [runners](#who-answers-for-a-runner),
and their scratch runs and bisects that wait or run. Their commit signatures and approvals stop
counting, and project deletions that they scheduled don't happen. Invites to the server that they
sent as an admin and nobody accepted go away. A running server applies a ban
from the command line to open pages, terminals, runs and bisects within 5 seconds, and to debug VMs
within 30. An unban brings back
runners, signatures and approvals; the person signs in again.

What the person set up in a project stays, as it belongs to the project: secrets, deploy
settings, hosts, private inputs that they approved, and collaborators they added or invited. **After
banning a maintainer who meant harm, check the settings of their projects.** Scheduled lock updates
run as whoever saved them, so another maintainer has to save them again. The last server admin can't be
banned or lose the role.

`release-login` is for a listed login whose GitHub account is lost: the next account that signs in with
it becomes an admin.

### Sign-in limits

One client address may fail each way to sign in (GitHub's answer, a bearer
token, a CLI code) 30 times a minute, and start 100 sign-ins in 10 seconds; more get
`429` with `Retry-After`. Tokens that work are never refused. IPv6 addresses
count by their /64 network. Behind a reverse proxy, the client is the one in
`X-Forwarded-For`, which the server believes only from
`--trusted-proxies` (`SHELTER_TRUSTED_PROXIES`, addresses and networks, separated by
commas; default `127.0.0.0/8,::1`). **Set it if the proxy runs on another
machine**, else all clients share the limits of the proxy.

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
shelter-server token confirm --user <github-login> <key>           # after a restore; or --all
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
needs no token.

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

### Project secrets key

Project secrets and the SSH CA keys of projects are encrypted in the database with
the key in `secrets.key` in the data directory. So are the backups, those of the data of
apps and [those of the database](#backups-of-the-database). **Keep a copy of the file**, but
apart from the data: whoever has both can read every secret.

Only a new server makes this file. From then on, the server doesn't start if it is
missing, or isn't the key of the database: a new one could read nothing of what is
there. Put your copy back then.

If the key is lost for good, so are the secrets and all backups, but not the data
itself. With the server stopped, delete them and make a new key. This is also the way for a
server from an older version that never had the file:

```sh
shelter-server reset-secrets --data /path/to/data            # says what would go
shelter-server reset-secrets --data /path/to/data --apply
```

Then let each project enter its secrets anew. Projects also get a new SSH CA key, which
their deploy targets have to trust.

### Credentials for private flake inputs

A secret with "Private flake input fetch" lets CI fetch locked inputs from its hosts.
It never enters a virtual machine: the server's proxy adds it to the requests. Who
writes a `flake.lock` chooses what is fetched, so the credential serves only

* the inputs of a commit that is, or was, the head of the default bookmark, and
* for any other commit, those inputs that the head of the default bookmark locks
  identically, down to the hash.

Scheduled lock updates of Shelter itself also get the credential for new commits of
repositories that the default bookmark locks already, as long as the proposal has no
commit of anyone else. A repository that is new there, such as one that an updated
input started to use, waits for a maintainer like in any other proposal. So does a
tarball whose URL changed.

The check of a proposal that asks for any other such input fails, and names the inputs. A
maintainer can then choose **Allow private inputs and run check** on the proposal's Checks
page, which lists them. This lets the code of that commit read them, so look at the lock
file and the changes first. It counts for that one commit: the next push needs another
approval. The database keeps who allowed what (`ci_input_approvals`).

The sources are cached on the server per project, and deleted when one of its fetch
secrets changes or is deleted. Remote runners don't cache them.

People without a role in the project see only the status of jobs whose commit has an
input on a host of such a secret, also after the secret is deleted. The audit log
in the settings lists each fetch, also one that failed, with its job.

Jobs of commits with private inputs, from such a host or from a private project on this
server, share a build cache only with jobs that have the same ones. When a commit adds
or drops the first input from a host or project, its job builds everything again.

**The binary cache is not restricted that way.** Trunk builds are published in it for
everyone who can read the project, and a build can contain the source of its inputs.
The same holds for a private project on this server that allows another one to use it
as an input: readers of the other project can download what its trunk builds from it.

## Limits of a push

A push is refused, with `400` and a message that names the commit and what is
wrong with it, if it adds more than

| What | Limit | Error code |
| --- | --- | --- |
| Folders nested in each other | 512 | `tree_too_deep` |
| A path, in bytes | 4,096 | `path_too_long` |
| Parents of one commit | 1,000 | `too_many_parents` |
| Sides of the conflicts in one commit | 1,000 | `too_many_sides` |

| Labels of the sides of a conflict | for 1,000 sides | `too_many_sides` |
| A commit, with its message | 4 MiB | `bad_pack` |
| A tree, which is one folder of about 800,000 files | 32 MiB | `bad_pack` |
| A symlink's target | 1 MiB | `bad_pack` |
| A file | 512 MiB | `bad_pack` |
| Bookmarks and tags of the project together | 50,000 | `too_many_refs` |

All are fixed, and far beyond what real projects have. Deeper trees and longer
paths don't work in every client
([details](protocol/specification.md#615-folder-and-path-limits)). The work to
merge many parents or to show a conflict of many sides grows with the square of
their number, so one commit with some thousand would keep the server busy for
many seconds
([details](protocol/specification.md#616-parent-and-conflict-limits)). The limits
hold for every way into a project: `shl push` (which already stops before it
sends anything), uploads, proposals, merges, and edits on the web. Git over HTTP
is read-only. A refused push changes nothing, and the server drops the packs with
the commits that it can't take.

Other limits keep one push from using up the server. They answer `413`, and `shl`
splits what it sends to fit in:

| What | Limit |
| --- | --- |
| An uploaded pack | `--max-pack-mib` (1024), 1,000,000 objects, 16 GiB of decoded objects, 256 MiB of commits |
| A push, an uploaded pack with its base packs, and a project | `--max-index-mib` of memory for commits and object lists |
| A push | 10,000 bookmarks and tags, 4,096 packs |
| What one user uploaded and no push published, over all projects | `--upload-quota-gib` (128). It is dropped after 24 hours |

The server keeps every commit with its message, and the list of all objects, of the
projects in use in memory. `--max-index-mib` limits the memory that these take, by an
estimate that is a bit higher than what the server uses at any time:

| What | Counts as |
| --- | --- |
| An object, commits too | 320 bytes, and 96 more if the server keeps a delta of it |
| A commit | 1 KiB more, twice its message and names, and 96 bytes for each parent, root tree and conflict label |

All loaded projects together have one and a half times the limit, and what is being
uploaded and pushed one and a quarter. A push takes the same once more while it is
checked and published, so up to four times the limit is in use. By default, the limit
is a fifth of the memory of the machine or cgroup, after what the caches take:
`--cache-mib`, and up to 2 GiB for uploads. That is 5.9 GiB with 32 GiB and 16 cores,
and never less than 64 MiB.

The commits of scratch runs that somebody reads count with the projects, and are the
first to leave the memory. When the projects have no more room, the server unloads
some that nobody uses, or answers `503 projects_busy` if there are none. A project that needs more than one and
a half times the limit isn't loaded at all. It answers `500` with what it needs, and
other projects stay loaded. `shelter-server prune` works on it all the same.

A response keeps its project in memory. So the server breaks off one whose client
takes nothing for two minutes, or less than 8 KiB a second on average.

A fetch that the server plans for one client takes memory for each object it sends. A
user can have 16 of those running at once. They are shallow clones, clones of one
branch, fetches of what changed, and full clones that have no snapshot. Others wait:
Git clients for as long as it takes, `shl` for 30 seconds at a time, after which it
gets `503 uploads_busy` and asks again. Full clones that get a stored snapshot, or
wait while one is built, don't count, so any number of CI jobs can clone with one
account. Of uploads, and of fetches with a list of more than 256 KiB, at most 32
requests of a user wait; others get the `503` at once.

Lower `--upload-quota-gib` if the disk is smaller than what your users could fill, and
raise it for a larger import.

Two pushes with `shl` into empty projects show what to expect. Client and server ran
on one machine with an AMD Ryzen 7 9700X (8 cores), 30 GiB of memory and an NVMe
disk, with an earlier version of the server that used more memory, and without
compaction:

| | git/git, all of `master` | nixpkgs, from the start to March 2017 |
| --- | --- | --- |
| Commits, objects | 83,404, 415,102 | 103,791, 842,215 |
| Sent | 103 MiB | 600 MiB |
| Stored | 3.4 GiB | 5.0 GiB |
| Commits and object lists on disk | not measured | 77 MiB |
| Whole push | 6 min 15 s | 4 min to 4 min 30 s |
| Of that, the check after the last upload | not measured | 40 s to 65 s |
| Most memory of the server | 1.6 GiB | 2.6 GiB |
| `git clone` | 1 min 48 s | 1 min 32 s |

All of nixpkgs has 1,153,428 commits and 8,586,048 objects (December 2026), and was not
pushed as a whole. If the rest is like the first part, it needs about 5,000 MiB of
`--max-index-mib`, which a machine of 28 GiB has by default, and 55 GiB on disk. Its
folders have grown since, so expect more.

Uploads are stored with each object compressed by itself, so they take several
times the size of a Git repository.

A user can have two uploads, pushes, new proposals from uploaded commits, or scratch
runs running at once; more wait for up to a minute, and
then get `503 uploads_busy`. The server decodes uploads and checks pushes
on a quarter of the cores, at most four at once. Long ones take turns of two
seconds with the others, so a large import doesn't hold up small pushes, of its
project or another. Four times as many can be started; more wait. After
45 minutes, with its waits, the decoding of an upload is stopped with `503 timeout`,
and the check of a push after six hours. What runs for more than a minute has only
half of the places, so that short work always gets some soon.

The check of a push goes on when the client leaves. `shl` gets a sign of life every
20 seconds and waits as long as the check takes; a push that was interrupted finds
the check, or its result, when it is sent again within an hour. A restart of the
server, or a prune or a compaction of the project, loses it, and so do 32 later
checks of the same user.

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
once, in all projects together, and at most two of one project. People without
an account get at most two of them, and one in each project. One that waits
longer than 5 seconds answers `503 merges_busy` with `Retry-After`.

## Parser processes

Some source files crash the parsers of the Code page's symbols and of the Flake
page's module options, or make them take gigabytes or minutes. The server
therefore runs these parsers, and that of wiki pages, in child processes, which
`ps` shows as `shelter-server parse-worker`. They have no access to the server's
environment variables. These limits are fixed:

| Limit | Value | Beyond it |
| --- | --- | --- |
| Processes at once | 4, and 2 for one project, for one user, or for all signed-out visitors together | The request waits up to 5 seconds, and then answers `503 parsers_busy`. A wiki search answers without the pages that it couldn't read |
| Memory of a process | 256 MiB, without the program itself | It ends |
| Time | 2 seconds for the symbols of a file, 1 second for the module options of a file and 5 for a commit, 3 seconds for a wiki page, 5 seconds for a clean-up of `flake.nix` | It is stopped |

So they take at most 4 cores and 1 GiB beside the server. The page says that the
file has no symbols, or names the files whose options are missing. The log has a
warning for each process that crashed or was stopped. A crash writes no core dump.
The memory limit needs Linux.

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
| Time to parse one page | 3 seconds | Found by name only |
| Kept text, for all projects | 128 MiB | The texts that were not searched for the longest time go |

The results tell readers when one of the first five cut a search short. The kept
text comes on top of `--cache-mib`. Text takes a little more than twice the size
of its files there. The server reads at most four wikis at once, and the text of
each can take up to 64 MiB more until it is read. A restart drops all of it.

## Sandbox CI

With `--ci-vmm` and `--ci-image`, the server evaluates flakes and runs their
checks in virtual machines, one job at a time. It needs x86-64 Linux 5.12 or
later, access to `/dev/kvm`, and unprivileged user namespaces. The README says
how to build the two.

Builds and checks run in Nix's own sandbox inside the virtual machine. A
derivation sees only the inputs it declares, so a flake that reads undeclared
files, such as tools in `/bin` or other store paths, fails even if it passes on a
computer where the Nix sandbox is off.

### Lockfile updates

A project can let Shelter propose updates of `flake.lock` or `.tack/pins.lock.json`, by hand
or on a schedule. An input whose newest commit can't be found or read makes the run count as
failed, with the reason, and a schedule then tries again a day later at most. If someone else
changed the lockfile in the open update proposal, Shelter leaves it alone until it is merged or
closed. An update proposal from before Shelter recorded its own commits is left alone too, and the
next update opens a new one; close the old one if nobody changed it.

Some pins of a Tack project are only for `tack update`: those with `signers`, `tag`, `patches`,
`frozen` or submodules, also when their group sets it. Shelter can't verify signatures of
inputs. It skips these pins and names them, and never merges an update of one without a person.
A `.tack/pins.toml` that Tack would refuse stops the update.

A project can also let updates merge without a person. Shelter then merges one only if all checks pass, the
flake evaluates without errors, a CVE scan of the packages that CI builds finds no new ones, and nobody else added a
commit to the proposal. The trunk rules still apply. CI builds no NixOS or Home Manager hosts, dev shells, apps,
or packages for systems without a runner. These are not scanned and don't stop a merge, but an update that changes
only them is left for a person.

GitHub allows few requests per hour without an account. `SHELTER_GITHUB_TOKEN` in the server's
environment raises the limit for the updates of all projects. Use a token without any
permission. Shelter uses it only for public repositories; a private one looks like one that
doesn't exist, whatever the token can read.

### Outputs that don't evaluate

The check of a proposal fails if any output for its system doesn't evaluate, also one that
`nix flake check` passes over: the hosts of `homeConfigurations` and `deploy.nodes`, and the effects of
`herculesCI`. The build of the default bookmark would fail on it. An evaluation takes up to two
minutes. A host that takes too long gets an error, and the other outputs still count.

### Evaluation cost

Shelter evaluates each new tip of a proposal, after the checks that wait. The
**Nix impact** card on its Checks tab then compares the outputs with those of
the commit of the default bookmark that the proposal branched off, and what
evaluating them cost: the memory Nix allocated,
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
| `--ci-check-timeout-secs` | 300 | The builds and checks of one job. Fetching, evaluating and publishing have limits of their own, and so do the builds below |
| `--ci-cgroup` | `off` | Where each virtual machine gets a cgroup: `off`, `self`, or a path |

A job runs one large virtual machine, and while that one waits for downloads,
a second one of the same size that fetches them. Leave room for both next to
the server.

A proposal's check also builds the packages that the proposal changes, at most 16, to compare their closures and
known vulnerabilities with trunk's. They get 10 minutes on top. A package that takes longer is
left out of the comparison, but doesn't fail the check. A trunk job gets the same time for each thing
that only helps others: the default dev shell, if the project caches it, and code indices. If one of these
doesn't build, the log says so and the job still passes.

### Remote runners

`shelter-runner` runs CI jobs on another machine, such as an aarch64 one. It needs what the server needs for
sandbox CI, but no open port: it asks the server for jobs over HTTPS. An admin adds a runner for all projects in
the server's settings or with `shelter-server runner create`, and a project's maintainers add one for their
project alone. Either way the token is shown once.

On NixOS, use the module `nixosModules.shelter-runner` of Shelter's flake. It brings the runner, Playpen's VMM and
the guest image, and the settings page shows the lines to copy once you add a runner. `tokenFile` can't be in the
Nix store, where every user could read it. The runner's files are for its own user only, since they hold sources and
builds of private projects. Elsewhere, build the program with `nix build .#shelter-runner`.

Update the server first and then its runners, each with the VMM and the guest image of the same version: the
NixOS module does that by itself. With an image of another version, its jobs end with an error. When the versions of server and runner don't fit, the server refuses the runner with
`runner_outdated`, says which of the two to update, and lists the runner as outdated.

#### Who answers for a runner

A runner gets sources and secrets, and its results count. So it works only as long as whoever registered it may
do that:

| Runner | Stops when that person |
| --- | --- |
| of one project | is removed, leaves, gets a role below maintainer, or is banned |
| of all projects | is no longer a server admin, or is banned |
| from `shelter-server runner create` | never: the operator of the server answers for it |

A stopped runner gets no more jobs, sources, secrets or certificates, and nothing that it still sends counts,
also of a job that it is running, except for the project's secrets that it used, which the audit log gets. That job waits for another runner, except for an effect, which ends with an error. The
runner can keep what it has already received, so replace the secrets that such a person could read.

The settings show why a runner is stopped. Another maintainer, or an admin for runners of all projects, can **take
it over**. They answer for it from then on, and it gets a new token, because the old one and perhaps the
machine are still in the hands of the other person. Put the new token on the machine and restart the runner. If the
person gets the role back instead, the runner goes on by itself.

After an upgrade from a version without this, a runner belongs to the user who registered it. If they have lost that
right since, it stops: look at the runners in the settings, or at `shelter-server runner list`.

#### Which jobs a runner gets

A push or a proposal gets one job for each system that a runner builds for, or the server itself. The checks of
a proposal are pending until those of every system are over, and pass only if all of them do. A system whose
last runner is gone doesn't count, for the effects of a push and for schedules either. One whose runner is only
offline, paused or stopped does. A job goes to a runner of its system. Whoever runs a job, its result is the same:
the server decides what to build, publishes and signs the packages, and queues the effects.

A project's settings can ask for labels, such as `big-ram`. Its jobs then only go to runners that were registered
with all of them, and not to the server's own runner, which has none. The labels that a runner is started with don't
count.

If a project requires checks to merge, no change to its runners waives them: checks wait for a paused or stopped
runner, and once the last runner is removed, a proposal without a passed check can't merge. The proposal's
page says which runners are missing, or that none has the labels that the project asks for. Add a runner, or have a project admin turn the requirement off. Only a project that
never had a runner, on a server without sandbox CI, merges without checks.

* A job that takes secrets only goes to a runner that may have them: one of the project's own, or one that an
  admin allows to run effects. This is also true for every job of a project with a secret for private flake inputs.
  Without such a runner, these projects get no jobs for that system.
* While a project's production site is on, only such a runner, or the server's own, builds trunk, and adds to its binary cache, for the system that the
  site is built on. Without one, the builds of trunk wait. A runner that loses that right while it builds loses the job.
* When the last runner for a waiting job is removed, or may no longer have it:
  * Builds of a push stay queued until there is a runner for that system again. The push deploys without them.
  * Evaluations go to another system. Without one, a visit to the Flake page starts them again later.
  * Other jobs, such as proposal checks and effects, end with an error that says so. Start them again by hand.
* A paused runner takes no jobs, and what waits for it stays until you resume or delete it. A push whose build waits doesn't deploy until then. While all runners for a
  system are paused or stopped, new proposals still get checks for it, which wait, but new pushes get no builds.
* A runner that gets no answer from the server for a minute stops its job, and so does one that is paused, stopped or
  deleted. A result that the server could not store before that doesn't count either. The job then goes to another
  runner, but starts at most twice. A build of a push starts again however often you pause its runner. A build of trunk that passed
  without the production site, for example because production went on meanwhile, runs once more. So does a check of a
  proposal that passed without its preview. Effects are
  the exception, as they may have changed something: they end with an error and don't run again by themselves.
* A build of a push builds the packages that changed since the last build that passed for that system, also those of
  earlier pushes. So trunk stays failing until a broken package builds or is gone, also after a push that
  changes something else, and nothing of such a push deploys. The package is tried once for each push. A deploy bookmark
  goes by its own builds. If none has passed yet, the build takes what changed since the revision before the first
  one, or everything if there is none or it was never evaluated. Other packages aren't built until they change.
* All these packages have to build within the time limit of one job: 5 minutes, or what `--ci-check-timeout-secs` of
  the server or `--check-timeout-secs` of the runner says. One that takes longer keeps trunk failing until a job for
  [missing packages](#project-binary-caches), which has 10 minutes for each, has built it. The next build of trunk
  then takes it from the build cache, if it runs on the same machine.
* If someone takes over a runner that runs an effect, the next effect of that bookmark waits up to a minute and a
  quarter, as the old machine may only notice then.
* A runner that gets SIGTERM or Ctrl-C takes no new jobs and stops once its running ones have ended, so that a
  restart doesn't cut a deployment off. The NixOS module gives it `stopTimeoutSecs` for that, 2 hours by default.
  A unit of your own needs `KillMode=mixed` and a long `TimeoutStopSec=`.
* After each job, a runner brings its caches below `--build-cache-mib` and `--public-cache-mib`.
* Runners may send up to 16 files at once: 3 from the project runners that one user answers for, and 3 for each project
  from other runners. Other uploads wait. State files of effects have places of their own. An upload fails if it sends
  nothing for a minute, stays below 256 KiB a second on average after its first minute, or takes longer than half an
  hour.
* Restarting the server doesn't interrupt jobs on remote runners, if it answers again within that minute. The runner sends
  what the restart cut off again, also the result of a job. A result that arrives twice counts once.
* While the database takes no writes, the server keeps a result and tries again. If only the result can't be stored, the
  job ends with an error that says so.
* A runner starts a job once the server knows that it has it. If either of them stops right before, the job goes back
  to the queue, also an effect, and that is no start. After five times in a row it ends with an error, so that you see
  why it doesn't run.
* The server signs what a runner sends for trunk with the project's cache key, after checking that every file has
  the hash it claims. It can't check that the runner built it from the source, so add only machines you trust to
  build.

### Reproducibility checks

A project can have the outputs of trunk built again on a schedule. A result says whether every output was the same,
byte for byte, as in the first build. The job takes one derivation at a time, the one that waited longest first, each
for at most 30 minutes and an hour in total; the rest waits for the next run. It also ends early, between
two derivations, when builds or checks wait for the runner that it is on. If outputs differ, the Flake page lists the files, and both builds can be
downloaded for 7 days.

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
* Set `KillMode=mixed`, as [below](#running-under-systemd).
* Leave `OOMPolicy=` at its default. With `OOMPolicy=stop`, one virtual machine that runs out of memory stops the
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
| `build-caches/<project ID>/` | What a project's trunk jobs built, with what it needs at run time. Jobs with private inputs use a directory of their own, whose name goes on with `-` and a hash of these inputs | `--ci-build-cache-mib` (20480), for all projects together |
| `public-cache/` | Public dependencies that jobs of any project downloaded | `--ci-public-cache-mib` (20480) |
| `dependency-bundles/` | Sources of flake inputs | 8 GiB |

Files of the running job are in `scratch/` there, and those of effects, with their secrets, in `effects/files/`. A
server that starts empties both.

The rest lies next to it, in the data directory itself. Each directory has one
per project ID:

| Directory | Holds | Limit |
| --- | --- | --- |
| `debug-snapshots/` | Virtual machines of failed builds, for debugging | 2 hours, and `--ci-debug-snapshot-mib` (16384) for all projects together |
| `repro-nars/` | Both builds of outputs that did not rebuild bit for bit | 7 days and 2 GiB of each project |
| `effect-closures/` | What effects run | 8 commits and 8 GiB of each project, not counting those that a waiting or running effect or trunk's newest builds need |
| `effect-state/` | The state files that effects keep | None |
| `scip-indices/` | Indices for go to definition | The 64 newest indexed commits and 2 GiB of each project |
| `runner-uploads/` | What remote runners sent for jobs that still run | Until the job ends |
| `nix-cache-keys/` | The key that signs the project's [binary cache](#project-binary-caches). Back it up | None |
| `app-data/` | The [data of apps](#stored-data), and copies of it that wait to be stored | `--apps-data-mib`, and the copies |

They go when their project is deleted. A server that starts removes those of
projects that no longer exist, such as when a job of a deleted project wrote
them last. Not so in `app-data/`: a file there that the database doesn't know may be
the newest data, if an older database came back. The log names it, and it goes after 7 days.

A `build-cache/` there is from an older version. A server that starts deletes it, so
the first jobs after the update take longer.

The server brings the first two of `playpen/` below their limits between jobs, removing the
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

The [binary caches of the projects](#project-binary-caches) are separate.

### Project binary caches

Passing trunk jobs publish the packages they built, with what those need at run
time, in the project's [Nix binary cache](../agent-docs/nix-cache.md) for its
users. If trunk fails, a job of its own [adds those that build](#project-binary-caches). The files are stored with the pack files. Builds of proposals are never published.

A release can offer packages from this cache. Its page shows how to install them, but `nix profile install`
refuses some outputs, such as a single file. Use these from the store path, or unpack their NAR.

**Keys.** Each project's cache is signed with a key of its own. The server creates
it when it is first needed, in `nix-cache-keys/<project ID>/signing.key` in the data
directory. It stays the same when the project moves, and is deleted with the project.
The Flake page shows the public key, and so does
`GET /api/v1/projects/<owner>/<name>/nix-cache/public-key`. Back up `nix-cache-keys/`:
a project whose key is lost gets a new one, and its users have to replace theirs. To
replace a key that leaked, stop the server, delete the project's directory there, and
start the server again.

**Cleanup.** Nothing removes packages by itself. A maintainer can clean the cache on
the Flake page. What stays, each with all outputs of its derivation and what it needs
at run time:

* the packages of published releases,
* the packages of the latest builds of trunk, as many as the maintainer chooses,
* the packages that trunk has now, however old their build is.

The cleanup refuses to run while a trunk job of the project runs, before CI has
evaluated trunk once, and when it would remove more than the page showed. The server
then deletes the files in the background.

**Missing packages.** Each build of trunk that passes adds what it built. Afterwards, also if the build failed or
ran out of time, a job of its own adds the other packages of trunk that the cache lacks. So one broken package keeps no
other out of the cache, but a release only offers packages of a commit that passed. Deployments of the push come first, and it makes
room after the package at hand when builds, checks or deployments wait for the runner. It takes at most half an
hour; another one adds the rest. So does one after a job that was interrupted, or whose virtual machine didn't
start. After three such jobs in a row there is no other until the next build of trunk, and the Flake page
shows the log of the last one. When it starts, and every hour, the server looks for packages that no job is about to
add. What fails
three times, for example because it needs more than 4096 store paths, is left alone until its derivation changes
or a maintainer starts the checks by hand. The Flake page lists it with the reason under **Not in the binary
cache**. For a push that builds for several systems, this starts once all of them are done.

A project without pushes gets no builds. There, a maintainer opens the Flake page of trunk and
clicks **Run checks**. That runs the jobs of the last push again, on each system that has a
runner and no such job waiting already. Effects that ran for the push
don't run again. If the push had failed and passes now, its effects run, as they waited for it.

### Effects and deployments

An effect is a derivation that Shelter runs with network access instead of
building it, such as a deployment. Shelter takes the format of
[Hercules CI](https://docs.hercules-ci.com/hercules-ci-agent/evaluation), so
flakes that use `hercules-ci-effects` work: `herculesCI.onPush.<job>.outputs.effects`
run once a push passed its builds on all systems, and
`onSchedule.<job>.outputs.effects` at their `when`, in UTC, at the newest
commit of the default bookmark that passed. A schedule without an hour or a minute
gets ones that stay the same.

Each effect runs in a virtual machine of its own, as its own builder, with the
environment of its derivation. One effect of a bookmark runs at a time. A newer
push replaces those that still wait, except effects with `noSupersede = true`.
If the newer push is of the same commit, an effect that already runs counts for both.
If the build of an older push passes after that of a newer one, it doesn't change the
schedules, and only its effects with `noSupersede = true` run.
An effect never runs again by itself after an error, since it may have done part
of its work. Maintainers can retry it, or roll back to a commit whose effect passed.

When a project is deleted, its running jobs and effects stop within seconds on the
server's own runner, and within a quarter of a minute on others.

The project's settings have what effects may use:

* **Deploy bookmarks.** The default bookmark, and any others whose moves deploy too.
  Who may push the default bookmark may push these, and nobody else, so a
  reader's push never deploys. A bookmark that you add is checked first: its commits
  outside the default bookmark's history (at most 10,000) must follow the signature and conflict
  rules, and come from merged proposals. Only a project admin who may push the
  default bookmark can add one with other commits, after a confirmation.
* **Hosts.** An effect reaches the deploy hosts of the settings, the hosts of the
  project's HTTP and SSH secrets, and nothing else. Only server admins may allow hosts with
  private addresses.
* **Secrets.** An effect with a `secretsMap` gets the secrets that it names, and
  any other effect gets all. `HERCULES_CI_SECRETS_JSON` has a placeholder for each HTTP secret.
  The host puts the value in its place on requests to the secret's hosts. A host that sends
  a request back in its answer gives the value to the effect that way. SSH
  keys are in an agent on the host. One with hosts only signs logins on these: put
  their host keys, under the same names, in the known hosts of the settings. It takes
  OpenSSH 8.9 or later in the effect. A host without a port means port 22. A key
  without hosts signs for every host that the effect reaches. Only `file` secrets
  enter the virtual machine, so these have no hosts.
  The log shows `***` for the values of all of them, and for each line of a file and
  the value in lines like `KEY=value`. Lines below 16 characters and such values below
  8 are not masked.
* **Time.** 60 to 3,600 seconds. An effect can set its own with `effectTimeout`.

The log and the names of secrets and hosts are for people who may see the commit's
CI output, and the names only for maintainers. Each use of a secret, each SSH
signature, and each change of a secret with the person who made it, is a row in the project's audit log. If a runner is lost, or the server
stops, while it runs an effect, nobody knows what that used: the log then has each secret that
it was given, with its use as unknown. What the runner still reports in the next 24 hours is added,
unless someone took it over. State files (`getStateFile` and
`putStateFile`, up to 16 MiB each) lie in `effect-state/` of the project in the data
directory, also with S3 storage: back them up with the rest of it.

#### SSH and deploy-rs

Shelter has an SSH certificate authority for each project, and signs a
certificate for each effect that lasts as long as the effect may run. The deploy
settings show the NixOS configuration that makes a host accept them:

```nix
imports = [ inputs.shelter.nixosModules.shelter-ssh-ca ];
services.shelter.sshCa = {
  enable = true;
  caPublicKeys = [ "ssh-ed25519 AAAA..." ];
  authorizedPrincipals.root = [ "deploy" ];
};
```

`authorizedPrincipals` names, for each user of the host, the principals of the
deploy settings that may log in as it. Other users of the host accept no certificate.

Shelter's flake has an effect that deploys a [deploy-rs](https://github.com/serokell/deploy-rs)
node with its rollbacks:

```nix
herculesCI.onPush.default.outputs.effects.web1 =
  inputs.shelter.lib.effects.deployRs { deploy = self.deploy; node = "web1"; };
```

The profile is built before the effect starts, which evaluates nothing. The host
has to be in the deploy settings, with its key in `known_hosts`.

The **Fleet** of the Flake page lists the flake's `nixosConfigurations` and the nodes
of `deploy.nodes` that are none. For a host that an effect names in
`passthru.shelterHosts`, as this one does, it shows which commit the host runs and how far
that is behind, with buttons to deploy it. A host that no effect of Shelter deployed
shows as unknown. A badge beside a commit says how its effects went.

#### Dry runs

A scratch run can run the effects of a commit that is not on any bookmark, for
example with `shl ci run --effects`. `SHELTER_DRY_RUN=1` is then in their
environment. The HTTP secrets have their dry-run values, and requests to the hosts of
a secret without one get an empty answer and appear in the result instead of
being sent. The state API keeps what is written until the run ends. SSH works only if the
settings allow it, with principals of its own. Only maintainers get dry-run values
and SSH in their dry runs. In those of others, every request is recorded, `known_hosts`
is empty, and an effect only sees the names of secrets that its `secretsMap` asks for.
A dry run takes up to 32 effects and ends after 30 minutes. Its state files may take 64 MiB in all.
Without a runner that may run effects, a dry run is refused.

#### Effects on runners

Runners of one project may run its effects. A runner for the whole server runs
effects only after an admin allows it in the server's settings, because it then
gets the secrets of every project that deploys.

### Debugging failed builds

When a check or a trunk build fails, the server keeps the memory and the disk of
its virtual machine (x86_64 only). Whoever may debug the job can then start a
debug virtual machine that goes on right where the build ended, from the job's
page, with `shl ci debug`, or over MCP. Without one, the debug virtual machine
boots from the commit, which takes as long as preparing a job. Debug virtual
machines have no network and get no secrets. They run beside the CI job, each of
the size that `--ci-cpus` and `--ci-memory-mib` set, so leave memory for them.

| Option | Default | Limits |
| --- | --- | --- |
| `--ci-debug-sessions` | 4 | Debug virtual machines at the same time. 0 turns them off |
| `--ci-debug-sessions-per-user` | 2 | Those of one user |
| `--ci-debug-idle-secs` | 900 | How long one runs that nobody uses |
| `--ci-debug-session-secs` | 7200 | How long one runs in any case |
| `--ci-debug-snapshot-mib` | 16384 | Disk space for failed builds and for the checkpoints of debug sessions. 0 keeps none |
| `--ci-debug-snapshot-secs` | 7200 | How long a failed build is kept |

One session does at most 8 things at once, terminals aside, and lists at most
5,000 names of a directory.

A failed build takes up to the memory of its virtual machine plus what the job
wrote to disk. One that is larger than the whole budget is not kept, which the
server logs. Beyond the budget the least recently used go first, except those
that a debug virtual machine uses. They lie in `debug-snapshots/` in the data
directory, and hold the sources of the project and of its inputs. Checkpoints
lie in `playpen/snapshots/` and end with their session. Only when a snapshot or a
checkpoint is written is its size known, so until then each can take more than
the budget: the memory and the disk of its virtual machine.

A failed build only goes on with the VMM, the guest image and the kind of CPU
that it ran with. After an update of these, its debug virtual machine boots from
the commit and says so, and the server deletes what it had kept. It does the same
with one that is damaged. After an error that may
pass, the virtual machine also boots from the commit, but the failed build stays.

Files are read and written through symlinks that stay in the project, but not
through one that leads out of it.

Contributors of a project may debug its jobs, and the owner of a scratch run and
the maintainers a scratch run, as long as they may read all sources that the job
used. Someone who loses that access loses their virtual machines and terminals
within a minute.

### After a bad trunk commit

Proposal jobs read their project's build caches but never write to them. A trunk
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

   This covers remote runners too, also those that are not connected: from their
   next job of the project on, they all use an empty cache. The old files, which
   nothing uses any more, stay on a runner until it next asks for work. The
   command lists the runners that still have to delete them, and so does
   `shelter-server runner list` (`clears=`).

   The command refuses while a trunk job of the project runs, or is queued for
   this server or a connected runner, since it would save builds again. A
   server that crashed runs its jobs again after its next start. Jobs that wait
   for a runner that is not connected don't hold the command up, but it says
   how many there are. If one of them builds a bad commit, clear the cache again
   once it has finished. The same goes for a job that is queued while the
   command runs because trunk moved.

   The jobs that [add missing packages](#project-binary-caches) to the project's
   binary cache save builds too. The command deletes those that wait. If one
   runs, the command refuses once, and the job stops after the package that it
   builds, within about 10 minutes; run the command again then. No new one
   starts before the next build of trunk has passed.
4. Push the fix or the revert. Its job starts from the empty cache.

Then distrust what the project's [Nix binary
cache](../agent-docs/nix-cache.md) got in the meantime. Every trunk job that
passed between the bad commit and step 3 published signed packages, and any of
them may be built from bad entries, not only the bad commit's own. Clearing the
build cache doesn't take them back, and a new commit doesn't replace them: a
store path keeps its first entry for as long as the cache has it. Tell the users
of that cache which packages not to use, and make sure that the fix gives them
new store paths, for example with a new version.

### Known vulnerabilities

Shelter compares the runtime closures that CI built with a vulnerability
database: a project's Flake page lists the known CVEs of what trunk builds, and
a proposal shows those it adds. Without a database, both say "not scanned", and
automatic merges of lock updates that ask for "no new CVEs" don't happen.

Set `--vuln-feed-url` (`SHELTER_VULN_FEED_URL`) to one or more URLs, separated
by spaces:

| Feed | URL |
| --- | --- |
| NVD API 2.0: programs and C libraries | `https://services.nvd.nist.gov/rest/json/cves/2.0` |
| OSV: packages of one language | `https://osv-vulnerabilities.storage.googleapis.com/PyPI/all.zip`, also `RubyGems`, `CRAN` |
| A mirror | Any URL that answers with an NVD 2.0 response, an OSV record, an array of them, or a zip of OSV records |

The server reads them when it starts and then once a day. The NVD sends its
data in pages with a rate limit, so a full read takes about 20 minutes, or a few
with an API key (`SHELTER_NVD_API_KEY`). The new database replaces the old one
only after every feed was read completely. If one fails, is empty, or is too
large, the server logs a warning and keeps the old one. The database is
`vuln-db/advisories.json` in the data directory, at most 256 MiB, and is held in
memory once a report needs it. A server without internet access can get the file
by hand: put an NVD or OSV JSON document there.

A Nix store path only has a package's name and version. Shelter therefore
matches advisories for Python, Ruby, Perl, R and OCaml packages only with store
paths that name the language (`python3.12-urllib3-2.2.1`), and leaves out OSV
ecosystems that it can't tell apart by name (npm, crates.io, Go, Maven) or whose
versions are a distribution's own (Debian, Alpine). It doesn't know which patches
nixpkgs applied to a version. Accept such findings in the project's
[whitelist](../agent-docs/flake-page.md#cve-reports).

## Hosted sites

Shelter can host the static site of a project: its documentation, a web page, or a
web app that needs no server. For a program that does, see [Apps](#apps). Shelter builds the package `site` of the project's flake, and
serves the files of that package. Hosting is off until you set it up.

There are two kinds of sites:

| Site | Shows | Address |
| --- | --- | --- |
| Production | what trunk built last | `https://web-k3f9x2ab7q.example.org`, and a [custom domain](#custom-domains) if you like |
| Preview | what a proposal would change | `https://web-7-m2c8d4w1zt.example.net` |

The last part of an address is random. It stays the same when the project gets another
name.

**What you need**

* A server with [sandbox CI](#sandbox-ci), or [remote runners](#remote-runners). They
  build the sites.
* One domain or more. [One or several domains](#one-or-several-domains) helps you to
  choose.
* A reverse proxy with HTTPS. Examples for [Caddy](#caddy) and [nginx](#nginx) are below.
* A DNS provider with an API that your ACME client knows. The wildcard certificates need
  it. If yours has none, see [Certificates](#certificates).

In the examples, Shelter is at `shelter.example.com`. Previews are below `example.net`, and
production sites below `example.org`. Put your own names in their place.

### One or several domains

Use a domain of its own for previews and one for production, next to that of Shelter. A
browser then keeps them apart: a hosted page can't set cookies for Shelter, and a bad
preview can't give the other two a bad name.

One domain is enough if you trust everyone who can publish a site, for example with
`shelter.example.com`, `previews.example.com` and `sites.example.com`. It is weaker:

* For a browser, all three are the same site. A hosted page can set cookies for all of
  `example.com`, and so also for Shelter. It can't replace Shelter's own cookies, but it
  can sign people out of Shelter.
* Browsers block bad sites by their domain. One phishing page can get all of
  `example.com` blocked.

The names must not contain one another. `example.com` for Shelter and
`sites.example.com` for sites don't work together, and the server refuses to start. If
two of them share their last two parts, it only warns.

### The three options

Shelter serves the sites on a port of their own. Set all three options, or none:

| Option | Variable | Example |
| --- | --- | --- |
| `--sites-listen` | `SHELTER_SITES_LISTEN` | `127.0.0.1:7071` |
| `--preview-domain` | `SHELTER_PREVIEW_DOMAIN` | `example.net` |
| `--site-domain` | `SHELTER_SITE_DOMAIN` | `example.org` |

With the [systemd unit](#running-under-systemd) below, add this to `/etc/shelter.env`:

```sh
SHELTER_ORIGIN=https://shelter.example.com
SHELTER_LISTEN=127.0.0.1:7070
SHELTER_SITES_LISTEN=127.0.0.1:7071
SHELTER_PREVIEW_DOMAIN=example.net
SHELTER_SITE_DOMAIN=example.org
```

`SHELTER_ORIGIN` is the address that people type. It must begin with `https`, or nobody
can sign in to a private site. If the proxy runs on another machine, let both ports listen
on an address that only the proxy reaches, and set `SHELTER_TRUSTED_PROXIES` to the
address of the proxy.

If you change a hosting domain later, all sites move to it at once, and their old addresses
end. A CNAME of a custom domain then has to change too. If you remove the options, no site is
served, but the settings of the projects stay.

### DNS

| Name | Type | Value |
| --- | --- | --- |
| `shelter.example.com` | A, AAAA | your server |
| `*.example.net` | A, AAAA | your server |
| `*.example.org` | A, AAAA | your server |

Leave AAAA out if your server has no IPv6. If your DNS provider can put its own proxy in
front of a record, turn that off for the two wildcards. Their TLS has to end at your proxy.

### Certificates

You need one wildcard certificate for each hosting domain: `*.example.net` and
`*.example.org`. One certificate with both names works too. Certificate authorities such as
Let's Encrypt give wildcards only through the DNS challenge. Your ACME client sets a TXT
record `_acme-challenge.example.net` to prove that the domain is yours, and does so again at
each renewal. So it needs a token for the API of your DNS provider. Give that token the
hosting domains only.

If your provider has no API, make `_acme-challenge.example.net` a CNAME to a name at a
provider that has one. Most ACME clients can follow it.

**Shelter's name must not be in a certificate with a hosting domain.** Browsers reuse a
connection for all names in its certificate, and would send requests for Shelter to the
sites.

### What the proxy has to do

Any reverse proxy works if it does this:

| Topic | Rule |
| --- | --- |
| Hosts | `shelter.example.com` goes to the port of `--listen`. The two wildcards and all custom domains go to the port of `--sites-listen`. |
| Other names | They go to the port of `--sites-listen` too, or get no answer. Never send them to Shelter. |
| Host name | Pass the name that the browser asked for in the `Host` header. Shelter picks the site by it. With HTTP/2 and HTTP/3, that is the `:authority`. |
| HTTPS | HTTPS outside, plain HTTP to Shelter. |
| WebSockets | Pass them, to both ports. The sites need none, but apps do. |
| Request headers | Pass them unchanged. Without `Sec-Fetch-Site`, `Sec-Fetch-Mode`, `Sec-Fetch-Dest` and `Service-Worker`, Shelter can't keep the sites apart. |
| `X-Forwarded-For` | Add the address of the client, for both ports. Shelter believes it only from `--trusted-proxies`. Without it, all visitors share the limits of one address. |
| Caching | Follow `Cache-Control`. Never keep an answer that says `private`. |
| Buffers | Don't collect whole answers or uploads before you pass them on. An app can answer with a stream of events, and gets uploads of up to 64 MiB. |
| Compression | Optional. |

Shelter ignores `X-Forwarded-Host` and `X-Forwarded-Proto`. It doesn't limit how many requests a
client may send. That belongs in the proxy, and the examples below don't do it.

The files below ran with HTTP/1.1, HTTP/2 and HTTP/3, on Caddy 2.11 and nginx 1.30. The
certificates came from a local authority instead of a public one.

### Caddy

Caddy gets the certificates by itself. For the wildcards, it has to be built with the
[module of your DNS provider](https://caddyserver.com/docs/modules/). Put its name in place of
`<provider>`. Some modules want other settings than a token.

```caddyfile
{
	on_demand_tls {
		ask http://127.0.0.1:7070/api/v1/sites/custom-domain
	}
}

# Shelter
shelter.example.com {
	reverse_proxy 127.0.0.1:7070
}

# Previews and production sites
*.example.net, *.example.org {
	tls {
		dns <provider> {env.DNS_API_TOKEN}
	}
	encode zstd gzip
	reverse_proxy 127.0.0.1:7071
}

# Custom domains
https:// {
	tls {
		on_demand
	}
	encode zstd gzip
	reverse_proxy 127.0.0.1:7071
}
```

Open the ports 80 and 443 for TCP, and 443 for UDP too if you want HTTP/3. Without custom
domains, leave out the first and the last block.

For example, with Cloudflare as DNS provider, the module is
[caddy-dns/cloudflare](https://github.com/caddy-dns/cloudflare), and the line in the file becomes
`dns cloudflare {env.DNS_API_TOKEN}`. The token needs the rights `Zone.Zone:Read` and
`Zone.DNS:Edit` for the hosting domains. On NixOS, this builds Caddy with it:

```nix
{ pkgs, ... }:
{
  networking.firewall.allowedTCPPorts = [ 80 443 ];
  networking.firewall.allowedUDPPorts = [ 443 ];

  services.caddy = {
    enable = true;
    package = pkgs.caddy.withPlugins {
      plugins = [ "github.com/caddy-dns/cloudflare@v0.2.4" ];
      hash = ""; # the first build says which one belongs here
    };
    configFile = ./Caddyfile;
    environmentFile = "/var/lib/secrets/dns.env"; # DNS_API_TOKEN=...
  };
}
```

Caddy accepts the file with this module. Getting a certificate through Cloudflare is not checked.

### nginx

nginx gets no certificates by itself. Use any ACME client that knows your DNS provider. With
[lego](https://go-acme.github.io/lego/) 5, it looks like this (not checked, as it needs a real
domain):

```sh
lego run --accept-tos --email you@example.com --dns <provider> \
  --domains '*.example.net' --domains '*.example.org'
```

Run your client from a timer, and let it reload nginx after each renewal. The file below expects the
certificates in `/etc/ssl/sites` and `/etc/ssl/shelter`.

This file belongs into the `http` block, for example as `/etc/nginx/conf.d/shelter.conf`. It
needs nginx 1.25.1 or later, built with HTTP/3. Without HTTP/3, leave out the `quic` and
`Alt-Svc` lines.

```nginx
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      close;
}

server {
    listen 80 default_server;
    listen [::]:80 default_server;
    location /.well-known/acme-challenge/ {
        root /var/lib/acme-challenge;
    }
    location / {
        return 301 https://$host$request_uri;
    }
}

# Shelter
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

# Previews, production sites, and all names that no other server has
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

Use `$host`, not `$http_host`, which is empty with HTTP/3. `$host` has no port. If people reach
Shelter at another port than 443, the first `Host` line needs `$host:$server_port`.

#### nginx on NixOS

The same as a NixOS module. It also gets the certificates. Shelter has no NixOS module of its
own yet, so run it with a [systemd unit](#running-under-systemd).

```nix
{
  networking.firewall.allowedTCPPorts = [ 80 443 ];
  networking.firewall.allowedUDPPorts = [ 443 ];

  security.acme = {
    acceptTerms = true;
    defaults.email = "you@example.com";
    certs."sites" = {
      domain = "*.example.net";
      extraDomainNames = [ "*.example.org" ];
      dnsProvider = "<provider>"; # its name in lego
      environmentFile = "/var/lib/secrets/dns.env"; # the token, as lego wants it
      group = "nginx";
    };
  };

  services.nginx = {
    enable = true;

    # Shelter
    virtualHosts."shelter.example.com" = {
      enableACME = true;
      forceSSL = true;
      quic = true;
      extraConfig = ''
        add_header Alt-Svc 'h3=":443"; ma=86400' always;
        client_max_body_size 0;
      '';
      locations."/" = {
        proxyPass = "http://127.0.0.1:7070";
        proxyWebsockets = true;
        extraConfig = ''
          proxy_buffering off;
          proxy_request_buffering off;
          proxy_read_timeout 1h;
          proxy_set_header Host $host;
          proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        '';
      };
    };

    # Previews, production sites, and all names that no other host has
    virtualHosts."*.example.net" = {
      serverAliases = [ "*.example.org" ];
      default = true;
      useACMEHost = "sites";
      forceSSL = true;
      quic = true;
      reuseport = true;
      extraConfig = ''
        add_header Alt-Svc 'h3=":443"; ma=86400' always;
        client_max_body_size 64m;
        gzip on;
        gzip_vary on;
        gzip_types text/css text/javascript text/plain application/json application/wasm image/svg+xml;
      '';
      locations."/" = {
        proxyPass = "http://127.0.0.1:7071";
        proxyWebsockets = true;
        extraConfig = ''
          proxy_buffering off;
          proxy_request_buffering off;
          proxy_buffer_size 16k;
          proxy_buffers 8 16k;
          proxy_read_timeout 1h;
          proxy_send_timeout 100s;
          client_body_timeout 100s;
          proxy_set_header Host $host;
          proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        '';
      };
    };
  };
}
```

### Custom domains

A production site can have one domain of its own, such as `www.example.edu`. Its old address goes
on working. Every maintainer sees the domain in the settings, but only a server admin can set it:

1. Point the domain to your server. Make it a CNAME to the address of the site, such as
   `web-k3f9x2ab7q.example.org`. A name like `example.edu`, without a part before it, can't be a
   CNAME at most providers. Give it A and AAAA records.
2. Open the project's settings, section **Hosting**, and save the domain under **Custom domain**.
3. Let your proxy have a certificate for it, in one of the two ways below.

You can type names with other letters, such as `bücher.example`. Shelter stores and shows them as
DNS has them: `xn--bcher-kva.example`. A wildcard, an IP address, a port and a name below Shelter's
own domains don't work.

**With certificates on demand.** Some proxies can get a certificate when the first visitor comes.
They must not do so for every name, so they ask Shelter first:

```sh
curl -i 'http://127.0.0.1:7070/api/v1/sites/custom-domain?domain=www.example.edu'
```

The answer is `200` if the name is the custom domain of a site, and `404` for all others. The Caddy
file above does this. A new domain then needs no change to the proxy. Everyone can ask, also through
`https://shelter.example.com`. The answer doesn't say who can open the site.

**By hand.** Get a certificate for the name with your ACME client. As the domain points to your
server, the HTTP challenge is enough. Then add the name to the proxy. In nginx, copy the last
`server` block, set `server_name` and the two certificate lines, and leave out `default_server` and
`reuseport`. In the NixOS module, that is:

```nix
{
  services.nginx.virtualHosts."www.example.edu" = {
    enableACME = true;
    forceSSL = true;
    quic = true;
    extraConfig = ''
      add_header Alt-Svc 'h3=":443"; ma=86400' always;
      client_max_body_size 64m;
      gzip on;
      gzip_vary on;
      gzip_types text/css text/javascript text/plain application/json application/wasm image/svg+xml;
    '';
    locations."/" = {
      proxyPass = "http://127.0.0.1:7071";
      proxyWebsockets = true;
      extraConfig = ''
        proxy_buffering off;
        proxy_request_buffering off;
        proxy_buffer_size 16k;
        proxy_buffers 8 16k;
        proxy_read_timeout 1h;
        proxy_send_timeout 100s;
        client_body_timeout 100s;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
      '';
    };
  };
}
```

Before you set a domain, know this:

* **Remove it in Shelter before you give it up.** Whoever controls the DNS of a custom domain can
  sign in to a private site as the readers who open it, as long as Shelter has the domain. After you
  remove it, or give it to another project, all sign-ins on it end at once.
* **Mind the domain of Shelter.** A page on `www.example.com` can set cookies for all of
  `example.com`, and so for `shelter.example.com` too. Give such a name only to a site that you
  trust.
* A sign-in on a custom domain clears what the browser stored for that name. Another server may have
  used it before.

### Hosting a project

The flake needs a package `site` whose output is a folder with an `index.html`. It must not link to
other store paths. To use another package, or for an app that handles its paths itself, add
`shelter.toml` to the repository:

```toml
[site]
package = "docs"   # instead of `site`
spa = true         # unknown paths without a dot give index.html
```

Then a maintainer opens the project's settings, section **Hosting**:

* **Production** builds trunk and puts its site online. From then on, each push to trunk updates the
  site once its checks pass. A runner that may deploy has to build it: the server itself, a runner of
  the project, or one that an admin [allowed to run effects](#who-answers-for-a-runner).
* **Open to** says who can open the site of a project that is not public.
* **Previews** gives each proposal that changes the site a preview, once its checks pass. Switching it
  on builds nothing by itself: a proposal gets its preview with its next check. Switching it off gives
  up the addresses of all previews. Any runner that may take the project's jobs can build one, but only
  one that may deploy gives an [app](#apps) its secrets.

The proposal has a link to its preview. While a newer commit is being checked, or if it has no preview
yet, the link goes on showing the last one and names its commit.

The Flake page of the project shows the deployments, and rolls back to an earlier one. So does
[`shl site`](cli.md#sites).

| Site | Who can open it |
| --- | --- |
| Production of a public project | everyone |
| Production of another project | its readers, after they sign in, or everyone if **Open to** says so |
| Preview in a public project | everyone |
| Preview in another project | its readers, after they sign in, if they may also see the output of its checks |

* **Commits of outsiders.** A preview goes online by itself only if someone who has a role in the project
  pushed exactly this commit, or wrote it on the web. Shelter looks at the roles when the check ends.
  All others wait until a maintainer presses **Show preview**, also commits that Shelter made itself,
  such as after a merge of a part of the proposal. The approval counts for that commit only. A preview
  that waits stays that way if the author gets a role later.
* **Private inputs.** A site may contain the source of a private flake input. If everyone could open the
  site, it waits until a maintainer who can read that input presses **Publish anyway**. Until then, the
  last site stays online, and nobody sees the new one. For production, this also counts for later sites
  with that input. For a proposal it counts for that commit only, so the next one waits again.
* **Someone who loses access** can open a site for up to 30 seconds more.

| What | Limit |
| --- | --- |
| One site | 256 MiB, 20,000 files and folders |
| All sites of a project | 2 GiB. Waiting previews go first, then those of closed proposals, older production sites, and the other previews, but never the production site that is online |
| Kept for a rollback | 10 production sites |
| Previews of a project | 50. Those that are offline go first, then those built longest ago. The address stays |
| Preview of a closed or merged proposal | offline at once, deleted after 7 days. If the proposal opens again before that, it comes back, with what a check built meanwhile |
| Large downloads at once | 256 in all, 64 for each site, 32 for each client address |

### Apps

An app is a server program of a project. It takes the place of the site, in production and in previews, with
the same addresses, access and approvals. This server runs it in a virtual machine of its own, which starts
when someone opens the address and stops after 15 minutes without a request.

Apps are off until you say how much memory they may take:

| Option | Variable | Example |
| --- | --- | --- |
| `--apps-memory-mib` | `SHELTER_APPS_MEMORY_MIB` | `6144`, for 8 apps at once |
| `--apps-network` | `SHELTER_APPS_NETWORK` | `true`, only if apps may [reach hosts](#the-network-of-apps) |
| `--apps-data-mib` | `SHELTER_APPS_DATA_MIB` | `16384`, only if apps may [store data](#stored-data): for 12 apps in production, and previews |

The first one needs [hosting](#the-three-options), `--ci-vmm`, `--ci-image`, and a [cgroup](#cgroups) (`--ci-cgroup`),
which limits the memory of each app. The smallest value is 768, for one app.

> With this option, the server runs programs of its projects for as long as people use them. Only a virtual
> machine separates such a program from Shelter and from the other projects. It has no network without
> `--apps-network`. Whoever can push to trunk of a project with hosting picks the program, and so does everyone
> whose preview goes online. Leave the option out if you don't want that.

**Memory.** CI and apps don't wait for each other. Leave room for all of them at once: with the default options,
CI can take 32 GiB, half of that for [debugging](#debugging-failed-builds). With `--apps-network`, add 170 MiB for
each app, which the [connections to its hosts](#the-network-of-apps) can take in the server itself. At its start, the server warns if the
limits together are more than the machine has.

**In the project.** The flake needs a package with a server program for the system of this server.
`shelter.toml` says that it is an app:

```toml
[app]                                 # this line alone is enough for a package `app` with `bin/app`
package = "web"                       # another package. Its program is `bin/web`
command = ["bin/web", "--public"]     # another program in the package, with arguments
port = 8080                           # where it listens, from 1024 to 65535
health = "/healthz"                   # a path that answers 200 to 399 once the program is ready
secrets = ["SESSION_KEY"]             # the secrets that it needs, at most 16
hosts = ["db.example.com:5432"]       # the hosts that it needs, at most 16. Needs `--apps-network`
data = true                           # it keeps what it writes to `/data`. Needs `--apps-data-mib`
```

* The program gets the port as `PORT`. It has to listen on `127.0.0.1` or on all addresses.
* It runs as a user without rights in the folder `/home/agent`, where it can write. **What it writes is gone
  when it stops**, except in `/data` with [`data = true`](#stored-data). Without `--apps-network` it has no network.
* For production, the server starts a new app once before it goes online. If it doesn't start, the old one
  stays, and the Flake page shows why. This can add up to two minutes to the checks of trunk. If no place
  is free within 30 seconds, the new app goes online without this test.

**Secrets.** A maintainer saves the values that `shelter.toml` names in the settings, section **Hosting**, under
**Secrets of the app**. Production and previews have values of their own. Nothing falls back from one to the
other, and the secrets of effects are separate, also if they have the same name.

* The program reads the secret `SESSION_KEY` from the file whose path is in `SESSION_KEY_FILE`. Only its own user can
  read that file, which is in the memory of the virtual machine. The server itself keeps the value only in the
  database, encrypted. If the program writes it to a file, that is on the server's disk until the app stops.
* **Every commit on trunk can do what it wants with the values of production.** The merge rules decide what gets there.
* If trunk names a secret without a value for production, the deployment fails and says which. The old version stays.
  Save the value, then press **Deploy trunk**. A rollback is refused for the same reason, and an app that is online
  doesn't start any more once one of its secrets is deleted.
* **Use test data only for previews.** All previews of a project share these values, and every contributor can read
  them with a commit that shows them. If the project is public, everyone can open what that commit runs.
* A preview gets them only if everyone may read all that it was built from, and if each push to its proposal so far
  came from someone who has a role in the project now. **Show preview** gives none, nor does a push on top of an
  outsider's commits, although both show the preview. An update by the server itself, such as one of pins, ends them
  too, and so does landing a part of the proposal, unless it lands in the default bookmark. A contributor who
  reviewed the commits can open a proposal of their own with them, and so vouches for them.
* **Allow preview data** gives them to one commit anyway. Maintainers find it in the proposal, once its app was built.
  It names the secrets and hosts and who pushed without a role, and counts for that commit and those names only:
  neither for the next push, nor for a secret or host that is saved later, also under the name of one that was
  deleted. For a private input, the maintainer has to be able to read it. **Take back** stops the app within 20
  seconds. Review the commit first: it can send visitors what it gets.
* As for production, this server has to have built it, or a runner that [may run effects](#who-answers-for-a-runner)
  when its job ends. A preview from any other runner has no secrets until such a one checks the proposal again.
* A preview also starts without them, and its log says what is missing. So a program must not take a missing key for
  "no sign-in needed". Each preview has `SHELTER_PREVIEW=1`, so that it can use example data.
* **To replace a value**, save the new one, wait until the app has stopped, which takes up to 20 seconds, and then
  revoke the old one where it came from. Old values are not kept: a rollback gets the ones of today. A preview that
  was allowed the old value gets the new one, too. If it is the reason, press **Take back** first.
* The log shows `***` for a value, as for [effects](#effects-and-deployments). That stops accidents, but not a program that
  writes it in another way.
* The audit log in the settings says who changed a secret, who allowed it for which preview, and which commits got it,
  with one row for the starts of a day. For an HTTP secret, it also counts the requests of a day to each host. A crash
  of the server can lose the last minute of these.

**HTTP secrets** need `--apps-network`. Without it, a version that names one fails in production.

* The program finds a placeholder in the variable with the name of the secret, such as `STRIPE_KEY`, and sends that in
  the header, `authorization` unless you name another. The server puts the value in its place, outside the virtual
  machine, and only on HTTPS requests to the hosts of the secret. The placeholder is worthless elsewhere, and new at
  each start.
* **The hosts of a secret open nothing.** They have to be under **Hosts of the app** too, and in `hosts` of
  `shelter.toml`. If none is, the log says so. The ports of databases and port 80 never get a value.
* **A host can give the value away**, if it sends a request back, such as in an error page. The server refuses `TRACE`, which
  asks for just that. Use a secret only for hosts
  that you trust with it, and prefer keys that can do little. Someone who takes the program over can use it while they
  are in, but not take it along.
* For these hosts, the server opens the program's TLS connections. So the program has to trust the certificates in
  `SSL_CERT_FILE`, HTTP/1.1 and WebSockets work, and gRPC doesn't. The host needs a certificate of a public authority.
* The file `A` has its path in `A_FILE`, so no HTTP secret can have that name next to it.

**Hosts.** `shelter.toml` names the hosts that an app needs, and the settings say which of them it may reach, under
**Hosts of the app**, below its secrets. Production and previews have lists of their own here, too.

> Without `--apps-network`, **a version that names a host allowed for production fails there** with "This server
> gives apps no network." If a version that is online names one, allowing it takes that version offline within 20
> seconds. A preview starts without its hosts.

* A host is an exact name or address, without wildcards. Without a port it is for 80 and 443. `db.example.com` and
  `db.example.com:443` are two hosts: allow the one that `shelter.toml` names.
* A port other than 80 and 443 needs a name, not an address. With `hosts`, `port` can be neither 3128 nor the port of
  one of them, as the app reaches them there.

| To allow | Who |
| --- | --- |
| Ports 80 and 443, and those of databases: 5432 and 6432 (PostgreSQL, PgBouncer), 3306 (MySQL), 1433 (SQL Server), 27017 (MongoDB), 6379 and 6380 (Redis) | Maintainers |
| Any other port | Server admins |
| Private addresses, for each host by itself | Server admins |

* **Saving a host doesn't prove where it leads.** Shelter only knows an address that is private as it stands, such as
  `10.0.0.5` or `localhost`. It doesn't look names up, as they can lead elsewhere a minute later. So a maintainer can
  save a public name that leads to a private address. The app is refused that when it connects.
* **With private addresses, a name may lead anywhere**, also to this server itself or to the metadata of your cloud.
  Whoever controls its DNS decides that. Allow them only for names of your own.
* Nobody can widen a host by saving it again, as each save needs the rights for all that it allows. A maintainer can
  take private addresses away from a host, or remove it. What an admin allowed stays if they are no admin any more.
* If trunk names a host that neither list has, the deployment fails and says which. A rollback is refused for the
  same reason. A host that only previews have doesn't stop production: it starts without the host, and its log says
  so. So one list serves both.
* What is online keeps starting without the hosts that production lacked when it went there, also if you remove them
  for previews later. If you remove a host that production had, it stops and doesn't start any more until you allow
  the host again or put another version online.
* A preview gets hosts by the same rules as secrets, and **Allow preview data** names both. If an admin allows private
  addresses for one of them later, that needs another word.
* The audit log says who allowed or removed a host, with or without private addresses, and who allowed it for which
  preview.

#### Stored data

With `data = true`, the program finds a folder `/data` that is still there after a stop, a restart and a deploy: 1 GiB
for production, and an empty 256 MiB for each commit of a preview, which can be deleted when others need the room.
Nobody else can write to it, and only one version runs with the data of production at a time. When an app stops, also
with the server, all that it wrote is stored. A crash of the server ends it as a power cut does. A program that
confirms what it stores only after `fsync` loses nothing that it confirmed. PostgreSQL does that, and SQLite in its WAL
mode with `synchronous = FULL`.

```toml
[app]
command = ["bin/start"]
data = true
```

`bin/start` is a script of the package. SQLite needs only a path in `/data`. Use its WAL mode with `synchronous = FULL`:
in its default mode, a power cut can take back the commit that it confirmed last. PostgreSQL runs beside the program, as the
same user:

```sh
#!/bin/sh
set -e
export PGDATA=/data/postgres PGHOST=/tmp
if [ ! -e "$PGDATA" ]; then   # also if the first start was cut off
  rm -rf "$PGDATA.new"
  initdb --pgdata="$PGDATA.new" --auth=trust --no-instructions
  mv "$PGDATA.new" "$PGDATA"
fi
rm -f "$PGDATA/postmaster.pid"   # of a crash. Nobody else has this disk
pg_ctl start --wait --log=/tmp/postgres.log --options="-k /tmp -c listen_addresses="
trap 'kill $app; wait $app || true; pg_ctl stop --mode=fast; exit' TERM
web & app=$!
wait $app
```

Change tables in steps that the older version can live with: add a column first, and remove the old one only with a
later version. Then a rollback with the data of today works.

* **Each version is tried on a copy of the data** before it goes online or a rollback, for up to 90 seconds. So a
  change of the data that fails leaves the old version and its data alone. The program has `SHELTER_TRY=1` then, and
  no network, or it could send twice what waits in its data. `try_network = true` gives it the hosts of production
  also then, for an app that doesn't start without them. **What it sends from the copy is really sent**, also in the
  weekly test below.
* **What the old version stores during the try stays.** The new version starts with the data of that moment, not with
  the copy, so it changes the data a second time.
* **Backups.** The server makes one of each app that changed, every 6 hours, and before another version gets the data.
  They are encrypted with `secrets.key` and go where Shelter stores its packs. Before another version starts, the
  backup is a copy on the server's own disk, **beside the data**, and is stored after that. If it can't be stored, the
  version after that one doesn't start.
* **How many stay:** of those by time, the newest 4, one for each of the last 7 days and one for each of the last 4 weeks.
  Of those before another version and by hand, 5 each. If all of them take more than four times the size of the data,
  the oldest go first, but never the newest 2. What a restore or a rollback replaced has room of its own: for 7 days, the
  newest 5 stay, and the first of each day.
* Once a week, the server starts the app on its newest backup, without its visitors, to see that it works. The settings
  show the result.
* **Go back.** **Roll back** on the Flake page asks which data the older version gets: that of today, or that from just
  before a newer version got it. If that backup is gone, the page doesn't offer it, and nothing picks an older one.
* **Restore, download, delete.** The settings, section **Hosting**, show under **Data of the app** how much there is and
  all backups. A maintainer can restore one, download its files as `.tar.zst`, or make one now. What a restore replaces
  becomes a backup, too. Visitors wait while the data is switched.
* **Delete data** stops the app and makes a last backup. The app starts empty with its next visitor. All backups go after
  7 days, unless someone restores one before.
* A push never deletes data: if the next version stores none, or production is switched off, it stays until someone
  deletes it or the project.
* A server admin can give an app more than 1 GiB there, up to 64 GiB, as far as `--apps-data-mib` allows. At 90 %, the
  log of the app and the settings say so. Once the disk is full, the program gets an error.
* The audit log of the project says who backed up, restored, downloaded, deleted or enlarged the data.
* **An app that stops writes all of its data first**, however long a slow disk takes. Until then, visitors see "Starting…",
  its log says that the data is still being written, and nobody else gets the data: a restore, a rollback or a deletion
  waits for 90 seconds and then asks to try again. Only a machine that says nothing for a minute is ended without that.
* **If that takes longer than 10 minutes**, the log of the server names the project, and again each hour. The disk of the
  server may be slow, or broken. A maintainer can then end the app with **Restart** on the Flake page, in the settings, or
  with `shl site restart --force`. **What it has not stored yet is lost**, and the audit log says who did that. The next
  start checks the data as after a power cut.
* With much data, a new version starts later: its backup is made first, which took about 4 seconds for each
  GiB on an SSD, and the app is offline meanwhile. The page says so. If the data can't be copied within 30 seconds
  while the app runs, a deploy stops it for that.

[`shl site data`](cli.md#sites) does the same, but for deleting and the size.

For the disk, plan `--apps-data-mib`, two copies of the largest data, and the backups if they are stored on this
server. Below 1 GiB of free space, apps with data stop.

The data is in `app-data/` in the data directory, also with S3 storage. It can have a file system of its own, which has
to be a local one: ext4, XFS, Btrfs or ZFS, not NFS. If it isn't mounted, the server starts, but no app with data does.

> **Backups on this server die with its disk**, unless Shelter keeps its files in S3 or you copy `assets/` to another
> machine. See [Backups](#backups).

#### The network of apps

`--apps-network` lets the apps of all projects reach the hosts that their settings allow, and nothing else. The
program gets a proxy in `HTTPS_PROXY` and similar variables, and has to use it for ports 80 and 443: most HTTP clients
do. Hosts with any other port, such as databases, need nothing special, see [Databases](#databases-of-apps). The
virtual machine itself has no other way out and no DNS. The log of the app has a line for each host that the proxy
refused, at most 32 for each start. A program that doesn't ask the proxy gets none for a host that isn't allowed. It
finds no address for the name ("Temporary failure in name resolution"), or no open port ("Connection refused").

> **Strangers can use this network.** Whoever may open an app can make it send requests, and whoever takes it over can
> send anything to its hosts. They see the address of your server. Leave the option out if a service trusts that
> address alone, or if you don't want to answer for that traffic.

| What limits it | |
| --- | --- |
| Hosts | only those that `shelter.toml` names and the settings allow, looked up at each connection |
| Private addresses | refused, unless an admin allowed them for that host |
| Addresses of this server, also public ones, and `168.63.129.16`, the service of Azure for its virtual machines | the same. The addresses are those that the server had when the app started |
| Connections at once | 256 for each app. They can take 170 MiB of the server's own memory, outside the limit of the app, if they go to the host of an HTTP secret, about 120 MiB with plain `http://` requests, and 5 MiB for databases and other HTTPS |
| A silent connection | ends after 5 minutes, or after 1 hour if the app has a host with another port than 80 and 443 |
| Its time | connections end with the app, 15 minutes after its last visitor |

**What nothing limits:**

* How much an app sends or gets, and how many connections it opens one after the other. An app can use up your
  bandwidth or that of its hosts, and much of the server's processors: each new connection to the host of an HTTP
  secret takes two TLS handshakes there. If you have to stop it, remove the host, which takes up to 20 seconds.
* **A public address of this server that it doesn't know.** Some clouds translate it, so `ip addr` on the server doesn't
  show it. A maintainer can allow a name that leads there, and the app may get around a firewall that way. If
  something listens there that not everyone may reach, block that address for the user of the server with a firewall
  on this machine.
* What the program does with its private inputs: it can send them to its hosts.

#### Databases of apps

A program connects to `db.example.com:5432` by the name and port in `hosts`, and needs no proxy for it. Shelter leads
the name to an address in the virtual machine and passes the connection on to the host. This works for each host that
names a port other than 80 and 443. If `hosts` also has the name without a port, its web ports work in the same way.

* **Demand TLS, and check the name.** On most of these ports, encryption is the client's choice. TLS goes from the
  program to the database, so the certificate has to fit the name in `hosts`. One of your own can be a `file` secret.
* **Use the name, not an address.** The one that the program sees is in `127.0.0.0/8` and works only there.
* `localhost` is the virtual machine itself. For a database on this server, an admin allows another name that leads to
  it, with private addresses.
* **The program is always connected first**, and cut off then if the database can't be reached ("connection reset").
  * A list of servers helps only with some clients: with `host=a,b` and `a` down, `psql` and `psycopg2` give up, and
    `psycopg` 3 goes on to `b`.
  * A script that waits for an open port finds one at once, also if the database is down. Let it ask the database
    something, as `pg_isready` does.
  * A line `Blocked: …` in the log says that the address of the database is refused. Without one, look at the name, the
    port and the database.
* The app of a preview only reaches the hosts of the list for previews. If a name in that list leads to the database of
  production, so do the previews: Shelter goes by the name.
* Two names can happen to get the same address in the virtual machine, about once in many thousand apps. Then the
  app doesn't start, and says which. Use another name for one of them.

Tried with TLS and a checked name, MySQL and MongoDB only once:

| Database | Clients that work | What doesn't |
| --- | --- | --- |
| PostgreSQL 18 | `psql`, and a pool of `psycopg` | |
| MySQL 8.4 | `mysql`, `PyMySQL` | |
| MongoDB 8.2, a replica set of one | `mongosh`, `PyMongo` | `mongodb+srv://`, which asks DNS. Use the long form, with each member in `hosts` under the name that the replica set gives |
| Redis | `redis-cli`, `redis-py` | Redis Cluster and Sentinel, if they send clients on to addresses or other ports (not tried) |

SQL Server and PgBouncer weren't tried. A client that asks DNS itself finds no name, such as `dns.resolve` in Node.

**Starts and stops**

| What happens | What the app does |
| --- | --- |
| Someone opens its address | It starts, which takes a second or a few. A browser shows "Starting…" if it takes longer |
| Nobody uses it for 15 minutes | It stops. An open but silent connection is no use |
| A deploy, a rollback, a closed proposal, hosting switched off | The old one stops within 20 seconds. One with data stops once that is on the disk, which takes longer if the disk is slow. The new one starts with its next visitor, but not before that |
| One of its secrets or hosts is saved or removed, or its preview may have none any more | The same |
| It ends by itself, or doesn't start in 90 seconds | It starts again with the next visitor after 2 seconds, then 4, and so on up to 5 minutes |
| All places are taken | The app that nobody used for longest makes room, previews first. A preview never stops a production app |
| The server restarts | All apps end, and start with their next visitors |

**Log.** The Flake page and the proposal have a button **Log** with what the program printed last, and the card
**Site** says what the app does. So does [`shl site`](cli.md#sites). Only people with a role in the project see the
log, as it can hold what visitors sent. If a new app doesn't start, the end of its log is below the reason, for the
same people. Maintainers can press **Restart**, which also ends a pause, and an app that
[never gets done](#stored-data) with its data.

| What | Limit |
| --- | --- |
| One app | 512 MiB for the package and all that it needs, 512 MiB of memory, one processor, 2 GiB of disk |
| Previews that run at once | half of the places, but at least one; 2 for each project |
| Starts at once | 2 |
| Log | the last 256 KiB, for the last 32 apps that ran. In memory only |
| Secrets of a project's apps | 32 names. Up to 16 KiB together for production, and another 16 KiB for previews. The server looks for them in the log, with up to 5 MiB of its own memory for each app that runs, or 10 MiB if it has hosts |
| Hosts of a project's apps | 32 names, in both lists together |

On disk, a running app has its files and what it writes in `playpen/apps/` in the data directory, up to 3 GiB.
A start of the server empties that. It needs no backup.

If a program runs wild, switch **Production** or **Previews** of its project off. That stops its apps within
20 seconds. To stop all apps, take `--apps-memory-mib` away and restart the server. The settings and addresses stay, and
an app's address then says "This server runs no apps."

### Check that it works

Go from the inside to the outside. Each step needs the ones before it.

1. **Shelter serves sites.** On the server, ask for a site that doesn't exist:

   ```sh
   curl -s -o /dev/null -w '%{http_code}\n' -H 'Host: test.example.org' http://127.0.0.1:7071/
   ```

   This prints `401`. It is the same answer as for a private site, so that nobody can find those.
2. **DNS leads to your server.** Both print its address:

   ```sh
   dig +short test.example.net
   dig +short test.example.org
   ```
3. **The certificate and the proxy work.** From another machine:

   ```sh
   curl -s -o /dev/null -w '%{http_version} %{http_code}\n' https://test.example.net/
   curl -s -o /dev/null -w '%{http_version} %{http_code}\n' https://test.example.org/
   curl -s -o /dev/null -w '%{http_version} %{http_code}\n' https://shelter.example.com/healthz
   ```

   The first two print `2 401`, the last one `2 200`.
4. **Sign-in works.** Open `https://test.example.org/` in a browser. It goes to Shelter, asks you to
   sign in if you haven't, and then says "No site at this address."
5. **A site works.** Switch on **Production** in a project whose flake has a package `site`. When the
   checks of trunk have passed, open the link in the settings.

### If it doesn't work

| What you see | Reason and remedy |
| --- | --- |
| The settings have no section **Hosting** | The server runs without the three options, or the project is a wiki, or you don't maintain it. |
| The server stops with "must not contain one another" | Choose names that are not below each other. |
| "No runner of this project may deploy." | Allow a runner to run effects, or add one for the project. |
| "Nothing is deployed here yet." | The checks of trunk still run, or they failed. The Flake page shows why. |
| "Trunk has no package `site`." or "The proposal has no package `site`." | Add the package, or name another one in `shelter.toml`. |
| A proposal has no preview | It doesn't change the site, its checks haven't passed, or they passed before previews were on, or it had to make room for others. Run the checks again. |
| "This server runs no apps." | `shelter.toml` has `[app]`, and the server has no `--apps-memory-mib`. See [Apps](#apps). |
| "Trunk asks for the secret …" | Save a value for production in the settings, section **Hosting**, then press **Deploy trunk**. |
| "Trunk asks for the host …" | No list has it. Allow it in the settings, section **Hosting**, then press **Deploy trunk**. |
| "This server gives apps no network." | `shelter.toml` names an HTTP secret, or a host that is allowed for production, and the server has no `--apps-network`. See [the network of apps](#the-network-of-apps). |
| "The app can't have both hosts …" | Their names happen to get the same address, see [Databases](#databases-of-apps). Use another name for one of them. |
| "Blocked: … is not allowed." in the log of an app | The program asked for a host that `shelter.toml` doesn't name or the settings don't allow. |
| "The app doesn't start. Try again later." | Its log says why: button **Log** on the Flake page, or `shl site log`. |
| "All places for apps are taken." | All apps that run are in use. Raise `--apps-memory-mib` if the machine has the memory. A preview also says this if production apps hold the places, or if two previews of its project are in use. |
| "The data of the app is missing on this server. Restore a backup." | The app never starts empty by itself. A maintainer restores a backup in the settings, or you do it [for all apps](#after-a-loss). |
| "The data of apps is not on this server at the moment." | `app-data/` has no `store-id`, or that of another database. Is its file system mounted? If it is gone for good, see [After a loss](#after-a-loss). |
| "The disk of this server is full." | Less than 1 GiB is free for `app-data/`. |
| An app fails once with a text about its data after a crash of the machine | The disk of the server lost something that it had confirmed. The next start goes on without what was lost. If that isn't enough, restore a backup. |
| "Shelter could not start the app." | That is the server's fault. Its own log has the details. |
| `421` on every site | The proxy sends the hosting domains to the port of `--listen`. Send them to that of `--sites-listen`. |
| A custom domain shows Shelter | The same, for this domain. |
| `421` only now and then | One certificate has the name of Shelter and a hosting domain. |
| Each site gives "No site at this address." after a sign-in | The proxy doesn't pass the `Host` of the browser, or `--site-domain` is another domain. You see the same if you may not open the site. |
| A certificate warning on every site | The wildcard certificate is missing. `*.example.org` covers `a.example.org`, but neither `example.org` nor `a.b.example.org`. |
| A custom domain gives no secure connection | Ask the route above for it. If it answers `404`, save the domain in the settings. If `200`, look into the log of the proxy: often the DNS record doesn't lead to your server yet. |
| "This domain belongs to another site." | Remove it from the settings of the other project first. A project that waits for its deletion keeps its domain until then. |
| "Signing in didn't work. Open the page again." | The browser keeps no cookies for the site, or `--origin` has no `https`. |
| "Too many downloads at once" for everyone | The proxy is not in `--trusted-proxies`, or adds no `X-Forwarded-For`. All visitors then count as one. |
| A `502` from nginx on a sign-in | An answer has headers over 4 KiB. Add `proxy_buffer_size 16k;` and `proxy_buffers 8 16k;` next to `proxy_pass`. |

**Without HTTPS**, for a try on your own machine, use names below `localhost`. The cookies then work
without it. Open Shelter at `http://localhost:3000`:

```sh
npm run dev -- --origin http://localhost:3000 --sites-listen 127.0.0.1:7071 \
  --preview-domain preview.localhost --site-domain site.localhost
```

## Crawlers, CI and heavy read traffic

Reads of the protocol never make the server compress anything, so their cost is
proportional to the bytes served. Packs for Git clients are compressed, on at most
half of the cores (see [storage.md](storage.md#compress-once-copy-on-read)). On top
of that:

* **Clones are redirects to immutable snapshots.** A full clone gets
  `303 See Other` to `…/clones/{hash}`, a content-addressed response built
  once per ref state, so thousands of CI jobs cloning the same project cost
  the server one lookup and a copy of stored bytes each. Git clones over
  Smart HTTP have their own cached snapshots, and wait while one is built instead
  of each building a pack. At most 8 snapshots are built at once on the server, so
  they use up to 2 GiB of the data directory (8 times `--clone-cache-mib`).
* **Listing projects is cheap.** `GET /api/shelter/v1/projects` reads one row
  per listed project, and per project it leaves out because the caller may
  not read it, pages through at most 1000 at a time, and loads nothing into
  memory.
* **Objects are immutable URLs.** `GET …/objects/{kind}/{id}` responses
  carry `Cache-Control: private, max-age=31536000, immutable` and an `ETag`,
  and are sent zstd-compressed as stored to clients that accept it. Without
  credentials, which works for the public commits of public projects only, they
  are `public` with `s-maxage=60`, so a CDN may keep them for a minute at a time.
* **People without an account have limits of their own**, so a crawler slows
  down only other visitors:

  | At once | Limit | Past it |
  | --- | --- | --- |
  | Pages that render | 12, half of what the server renders | `503` with `Retry-After`; a user gets a page of their own at once |
  | Pages to sign in that render | 4 | `503` with `Retry-After` |
  | Reads behind pages and REST | 16 in all, 2 for each project, of 32 and 4 jobs | they wait, then `503` |
  | Clones, fetches, NARs, and other downloads | 16 | `503`; `401` for Git, which then sends the credentials it has |
  | Pages and their data over 64 KiB that wait to be read | 128 MiB together | `503` with `Retry-After` |
  | Merges and diffs over 32 MiB | 2 of the [3](#limits-of-merges), 1 for each project | they wait, then `503` |
  | Request bodies, also of browser calls and the sign-in of `shl` | 64 MiB together, 8 MiB each, and 60 seconds to send one. For pages, calls and the sign-in, the first 64 KiB don't count | `503`, `413`, `408` |

  A download may be as slow as it likes, but a client that takes nothing for two
  minutes loses its connection's place, and the download breaks off. When the
  limit is reached, `git` asks people without an account for a user name; they
  should try again later. A fetch request has at most 8 MiB, also unpacked, and
  200,000 entries, whoever sends it (`413`).
* **Pages of visitors are cached.** The server keeps the pages that it renders
  for people without an account in memory (up to 64 MiB), until the project
  changes or for 60 seconds, and renders each once however many ask for it.
  Pages of signed-in users render anew, except for the ones that a CDN may keep.
* **A CDN or caching proxy** in front can keep the pages of public projects, also for signed-in users, whose browsers add what
  is theirs. Those pages and the public downloads say so with
  `Cache-Control: public` and `s-maxage=60`. Every other page, and every other
  answer of the API and of Git, says `private`. So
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

## Stopping and restarting

At SIGTERM or SIGINT, the server starts no other CI job. An effect whose inputs
it still builds or whose virtual machine still boots goes back to the queue.
While effects run on its own runner, it waits for them and goes on answering, so
that remote runners keep their jobs. The import of an effect's closure, which
takes up to 5 minutes, is part of that. Then it closes its port, and requests,
builds and apps have up to 20 seconds to end. All of this takes at most
`--shutdown-secs` (default 30); what still runs is cut off. If an effect takes too
long, the port closes 20 seconds before that time is over, or after half of it if it
is shorter, and the effect goes on until the end.

Apps that [store data](#stored-data) may use all of that time to write it. If an
effect still runs 90 seconds before the end, or after half of the time if it is
shorter, they end then, before the port closes. A second signal ends the server at once.

| Cut off | What happens |
| --- | --- |
| A build or check on the server's own runner | It runs again after the start, once |
| An effect on the server's own runner, such as a deployment | It ends with an error and doesn't run again by itself: it may have changed something |
| An app | Its requests end. It starts again with its next visitor. An app needs up to 8 seconds to end, and then the time to write its data, which is long only on a slow disk. Only what a program wrote without `fsync` can be lost if it is cut off, and the log of the server names it |
| A job on a remote runner | Nothing, if the server answers again within about half a minute after it closed its port |
| A push, clone or other request | The client gets an error. A push is accepted as a whole or not at all |

Raise the limit if the server itself runs long deployments, or give them to a
[remote runner](#remote-runners). Raise it also if the log names apps that were cut
off. A restore, a rollback or a deletion of data that is cut off is done as a whole or
not at all, and the log names its project.

### Running under systemd

Let the unit start the server itself, from a checkout where `npm run setup` and
`npm run build` have run:

```ini
[Unit]
Description=Shelter
Wants=network-online.target
After=network-online.target

[Service]
User=shelter
# For CI, with access to /dev/kvm
SupplementaryGroups=kvm
WorkingDirectory=/srv/shelter
# Where the server finds its JavaScript runtime. Setup writes this file.
EnvironmentFile=/srv/shelter/.treat-local/server.env
# Your settings, such as SHELTER_ORIGIN and SHELTER_CI_VMM
EnvironmentFile=/etc/shelter.env
Environment=SHELTER_DATA=/var/lib/shelter
Environment=SHELTER_CI_CGROUP=self
Environment=SHELTER_SHUTDOWN_SECS=600
ExecStart=/srv/shelter/target/release/shelter-server
StateDirectory=shelter
StateDirectoryMode=0700
Delegate=yes
KillMode=mixed
LimitNOFILE=65536
TimeoutStopSec=630
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

* `KillMode=mixed` sends SIGTERM to the server alone, which then ends what it
  started. It matters if `ExecStart=` is `npm start`: with the default, the server
  gets two signals, and the second ends it at once.
* `LimitNOFILE=` is the number of files and connections that the server may have
  open. Hosting with apps can need about 4,000, and with `--apps-network` another
  512 for each app that runs. The server warns at its start if
  it may have fewer than it can need.
* `TimeoutStopSec=` must be a few seconds longer than `--shutdown-secs`. Its
  default is 90 seconds.
* The server does not read the checkout's `.env`; only `npm start` does.

The server binds its port before it touches any job, and starts its background
work last, so a start that fails leaves waiting jobs alone. It also refuses to
start beside files that belong to another database: see
[storage.md](storage.md#the-store-id).

## Backups

The server makes a backup of [its database](#backups-of-the-database) every hour, and one of the
[data of each app](#stored-data) every 6 hours. They go where the pushed files are: into the S3 bucket, or into the
folder `assets/`. **Three things are left to you:**

1. **Keep a copy of `secrets.key` in another place**, such as a password manager. Nobody can read a backup without it.
2. **Get the files off this machine.** With S3 storage, they are. Switch versioning on for the bucket, with a rule that
   deletes old versions after 30 days: that helps if someone who got into the server deletes all files. Without S3, all
   backups die with the disk. So copy `assets/` to another machine every day. The server may go on running, however long
   the copy takes:

   ```sh
   rsync -a --exclude=/tmp /path/to/data/assets/ backup.example.com:/srv/shelter-assets/   # 24 is no failure
   ```

   With `--delete`, that copy doesn't grow forever. But then keep a few days of it, as snapshots do.
3. **Note the settings of the server:** its options, the addresses, the GitHub client secret, `SHELTER_AUTH_KEY` if it
   is set, and the configuration of the proxy.

All else can go: the data of previews, build caches, logs of virtual machines. The closures that effects run are not in
a backup either, so a deployment from before has to be built again before it can be retried.

### After a loss

You need a machine with the same version of Shelter or a newer one, your copy of `secrets.key`, and the settings. What
people did in the last hour is lost, and what apps stored in the last 7. If you only have a copy of `assets/`, all since
that copy is lost.

1. Stop the old server if it still runs somewhere.
2. Put `secrets.key` into an empty data directory. Without S3 storage, put your copy of `assets/` there, too. All of it
   has to belong to the user of the server (`chown -R shelter: /path/to/data`). Folders in it can be links, or have file
   systems of their own.
3. Look what would come back. Run it as the user of the server, with its settings, as it needs the options of the store:

   ```sh
   shelter() {
     systemd-run --pipe --quiet --collect --uid=shelter --property=EnvironmentFile=/etc/shelter.env \
       /srv/shelter/target/release/shelter-server "$@" --data /path/to/data
   }
   shelter restore
   ```

   This reads the newest backup, tests it, and changes nothing. **So try it now**, also beside the running server. If a
   backup is damaged, or needs a file that is gone, the command says so and takes the one before. It also lists the
   numbers and times of all.
4. `shelter restore --apply` does it. It takes a minute more than it needs, as an old server that still runs has to end
   first. A backup that is older than a day has to be named: `--number 1234`.
5. Start the server with its settings.

**If step 4 is cut off**, by a power cut for example, run it again. It starts from the beginning until `shelter.db` is in
its place, which comes last. Until then, the store can belong to the new server already:

* The old server, if it still runs, ends with "Another server took over the files". That is right.
* The new one doesn't start, and says that `shelter.db` is missing.
* To go on with the old server after all, run [`adopt-store`](storage.md#the-store-id) there, and start it.

Once `shelter.db` is there, only data of apps can be missing. `shelter app-data restore --missing` gets it.

If only `shelter.db` is broken, do the same in the old data directory. Move `shelter.db`, `shelter.db-wal` and
`shelter.db-shm` elsewhere first. All other files stay, also the data of apps, which can be newer than the app: the server
backs it up before the app starts. Don't put a copy of `shelter.db` back that you made yourself: if the store has a newer
backup, the server doesn't start with it.

**What is different then.** Server admins find a list of what to look at in **Settings → Backups**, for a month:

* **Nothing is deployed, merged or deleted by itself** until a server admin confirms there that they have looked. So
  these wait: scheduled effects, lock updates and their merges, deletions of projects, and the end of the backups of
  data that someone deleted. In the lost hour, someone may have called them off, or they are done already. The card
  names the projects that go then: cancel that in their settings if it was called off.
* **Everybody signs in again.** Someone may have signed a stolen session out in the lost hour.
* **Access tokens are paused**, also those of `shl auth login`. Requests with one get `403 token_paused`. The start page
  tells its owner, who confirms it in **Settings → Paused tokens**. Nobody else can. On the server, you can, and a new
  token works at once:

  ```sh
  shelter-server token confirm --user <github-login> --all
  shelter-server token create --user <github-login>
  ```
* **CI runners are paused.** Maintainers resume those of their project in its settings, and server admins the others. On
  the server, `shelter-server runner enable <id>` does it. What people push until then is built after that.
* **Bans, roles, invitations, signing keys, secrets, and who can see a project** are as they were. Look whether one was
  changed in the lost hour. A project that someone made private then is public again.
* **Effects** don't run that waited, were due, or belong to a build that wasn't over. They may have run since, and maybe
  a newer one too. Look at what they deploy, and retry those that are needed.
* **Pushes** from the lost hour are gone from the server. Whoever pushed or fetched them still has them: `shl fetch`
  keeps all of it and says so, and the next `shl push` [sends it again](cli.md#after-a-restore-of-the-server). An older
  `shl` drops it from the repository with the next fetch, so update that first. If it is too late, update it, and run
  `jj op restore --what repo @-` right after that fetch. Then run `shl fetch` again, and push as usual. A project from the
  lost hour has to be [created again](cli.md#after-a-restore-of-the-server).
* **Numbers** of issues and proposals from the lost hour are given again.

**The wrong backup?** For a day, the server deletes nothing that was in the store. Stop it, and move `shelter.db` elsewhere
as above. `shelter restore` lists all backups with their times. Take another one with `--number`. The newest ones can be of
the wrong state, as the server went on making them.

**Never let two servers use one store.** One would delete the files of the other. So a restore makes the new server its
owner. An old one that still runs sees that within a minute, closes its port, and ends. It doesn't start again either,
unless you tell it that it is the right one, with [`adopt-store`](storage.md#the-store-id).

**If only `app-data/` is lost**, stop the server and run `shelter app-data restore --missing`. It takes the last backup of
the data that each app had, none of data that someone replaced or deleted, and leaves data alone that is still there. It
needs the directory gone: one without `store-id` looks like a file system that isn't mounted, so **look first whether it
is.** If the directory has a new, empty file system of its own, copy the mark of the data directory there, as the user of
the server: `cp store-id app-data/`. If only the data of one app is lost, use **Restore** in its settings.

### Backups of the database

Every hour, the server copies `shelter.db` and the small files that nobody can make again: `auth.key`,
`commit-signing.key`, `nix-cache-keys/` and `effect-state/`, also behind links. It encrypts them with [`secrets.key`](#project-secrets-key)
and puts them into the store: `assets/database/`, or `database/` in the bucket. People go on working meanwhile. Once a
day, it reads the newest one back and tests it.

* **It keeps** the newest 4, and for 7 days the one of each day that passed the test. So there are at most 11.
* **Each takes** about a fifth to a third of the size of `shelter.db`. While one is made or tested, a copy of
  `shelter.db` is in the data directory. If less than 1 GiB would stay free, the server makes none.
* **Packs stay longer:** what a merge of packs or a prune replaced stays until the last backup from before is gone, so for
  up to 7 days. Nobody can read it meanwhile.
* `--database-backup-minutes` says how often (60). With 0, there are no new ones, and the old ones go after 7 days.

**Settings → Backups** shows server admins when the last one was made and tested, and what fails. It asks whether you have
a copy of `secrets.key`, once for each key. If three in a row are missing, or none passed a test for two days, the start
page says so to admins, too.

`shelter-server backups` lists them. It ends with an error in the same two cases. So your monitoring can run it.

## Upgrades

Upgrade every process that uses a data directory at once: stop the serving
processes and any `shelter-server prune`, `unpin` or `token` jobs (cron
included), install the new binary, start again. Rolling upgrades are not
supported. An older binary reads newer operations without the fields it
doesn't know, such as proposal refs, and its next write (a push, compaction
or prune) would drop them for good. See [storage.md](storage.md#records).

The server adds missing tables and columns when it starts. The first start of a version
that records the size of each stored file asks the store for them, one after the other,
before it listens. With S3, that is one request per file. The S3 user has to be allowed to list
the bucket (`s3:ListBucket`), or the server doesn't start.

Only one server can serve a data directory. It locks `server.lock` there until it
ends, and a second one refuses to start before it changes anything. `prune`,
`unpin`, `token` and the other commands may run beside it.

With sandbox CI, build the VMM and the guest image from the same checkout as the
new server, and set `--ci-vmm` and `--ci-image` to them before you start it. The
three change together: with an image of another version, the server starts, but
its jobs end with an error that names the versions. A new image starts with empty build caches, so the first jobs take longer. Then update
the [remote runners](#remote-runners) in the same way. All of these machines need
Linux 5.12 or later: with an older kernel, no virtual machine starts.

## Removing a pushed secret

Force-push the refs that reach it away, then run
`shelter-server prune <project>`. If the commit was pinned for proposal
history (a proposal's old head, or an old position of an open proposal's
source or target bookmark), prune keeps it: release it first with
`shelter-server unpin --project <project> <commit-id>...`. See
[storage.md](storage.md#prune).

Nobody can read the secret any more then. But the store keeps its bytes for up to 7 days, for the
[backups of the database](#backups-of-the-database). To erase them at once, delete these backups. A server that runs
makes a new one within a minute:

```sh
shelter-server backups delete
```

With S3 storage, a bucket with versioning keeps all that Shelter deletes, until its rule deletes old versions. If you
can't wait for that, delete all old versions there.
