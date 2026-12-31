# The `shl` CLI

`shl` is a full `jj` binary with Shelter commands added. It is built on
**jj-cli 0.44**, so every jj command works as usual (`shl log`, `shl new`,
`shl rebase`, …), with the same config, revsets, templates and UI. You can
keep using the stock `jj` 0.44 binary for local work in the same repository
and use `shl` only to talk to a Shelter server, or reach the Shelter commands
from `jj` through the aliases in the [README](../README.md#using-the-cli).

* The repository uses jj's **Git backend**. `shl init` and `shl clone`
  follow jj's `git.colocate` setting (on by default in jj 0.44), or
  `--colocate` / `--no-colocate`. A colocated workspace has `.git` in its
  root; otherwise the Git objects live in `.jj/repo/store/git`.
* Shelter remotes also work in a workspace made by `jj git init` or
  `jj git clone`.
* Shelter never runs Git, never speaks the Git protocol, and never writes
  your Git config (`shl dev` runs Nix, which does fetch with Git): Shelter remotes live in `.jj/repo/shelter/remotes.toml`.
* Remote-tracking bookmarks are regular jj remote bookmarks (`main@origin`),
  so `jj log`, `jj bookmark list --all`, `jj bookmark track`, and revsets
  like `trunk()`, `remote_bookmarks()` and `immutable_heads()` work.
* Shelter mirrors them as Git refs `refs/remotes/<remote>/<name>` in the
  backing Git repository. See [Git refs](#git-refs).
* Every `shl` command that changes the repository is recorded as a single
  jj operation (`jj op log`), and `jj undo` reverts its local effect. A push
  that signs commits records the signatures as an operation of their own.

`shl --version` prints both versions, e.g. `shl 0.1.0 (jj 0.44.0)`. The jj
version must match your `jj` binary because both write the same on-disk
repository format.

## Commands

```text
shl init [DEST] [--colocate | --no-colocate]
shl clone PROJECT [DEST] [--remote NAME] [--colocate | --no-colocate]
shl fetch [--remote R] [-b NAME]… [--no-tags]
shl fetch --commit COMMIT_ID… [--remote R]     get commits that no bookmark has
shl push  [--remote R] [-b PATTERN]… [--all] [--tracked] [--deleted]
          [-c REVSET]… [-r REVSET]… [--named NAME=REVSET]…
          [--dry-run] [--allow-empty-description] [--allow-private] [--allow-conflicts]
shl proposal [-r REVSET | -b BOOKMARK] [--to BOOKMARK]   alias: shl pr; create or update
             [-t TITLE] [-m BODY] [--draft] [--cut REVSET]…
             [--depends-on REF]… [--related REF]…
             [--new] [--dry-run] [--web] [--remote R]
shl proposal NUMBER [-r REVSET] [-t TITLE] [-m BODY] [--draft] [--cut REVSET]…
             [--depends-on REF]… [--related REF]… [--dry-run]
shl proposal list [--mine] [--state open|draft|merged|closed] [--remote R]
shl proposal view [NUMBER] [--web] [--remote R]
shl proposal fetch NUMBER [--remote R]         track and fetch pr-NUMBER
shl proposal checkout NUMBER [--group N] [--remote R]
shl proposal untrack NUMBER [--remote R]
shl ci run [-r REVSET] [--effects [--effect NAME]] [--detach] [--allow-private] [--remote R]
shl ci delete RUN [--remote R]
shl ci inspect JOB [--json]
shl ci bisect --good REV [--bad REV] [--check [NAME] | --max-closure-delta MIB | --no-cve CVE]
              [--max-steps 12] [--detach] [--json]
shl ci debug start JOB | list JOB
shl ci debug exec SESSION [--drv NAME] [--cwd DIR] [--timeout SECS] -- COMMAND…
shl ci debug read | write | ls | rebuild | checkpoint | reset | diff SESSION …
shl ci debug apply | promote | shell | stop SESSION …
shl site status [--json] | rollback [DEPLOYMENT] [--data-before] [--untried] | deploy [--remote R]
shl site log [DEPLOYMENT | --preview PROPOSAL] | restart [--preview PROPOSAL] [--force]
shl site data status [--json] | backup | restore BACKUP [--untried] | download BACKUP FILE
shl dev [TARGET[#ATTR]] [--rev REV] [--no-cache] [--remote R] [-- COMMAND…]
shl nix develop | run [TARGET[#ATTR]] [--rev REV] [--no-cache] [--remote R] [-- ARGS…]
shl nix eval ATTR_PATH [-r REV] [--project PROJECT] [--json]          alias: shl flake
shl mcp [--server S]                           MCP server on stdio, for coding agents
shl remote add NAME PROJECT | remove NAME | set-url NAME PROJECT | list
shl project create PROJECT [--remote NAME] [--default-bookmark main] [--description TEXT]
shl project info   [TARGET]
shl project list   [SCOPE]
shl project log    [TARGET] [-n 20]            server-side operation log
shl project edit   [TARGET] [--description TEXT] [--default-bookmark NAME]
                   [--path NEW_PATH]           edit, or move on the same server
shl project collaborators list   [TARGET]
shl project collaborators invite USER [TARGET] [--role admin|maintainer|contributor]
shl project collaborators role   USER ROLE [TARGET]
shl project collaborators remove USER [TARGET]     also cancels an open invite
shl project collaborators leave  [TARGET] [--yes]
shl project invites list [--remote R | --server S]
shl project invites accept PROJECT | decline PROJECT
shl project delete [TARGET] [--yes | --cancel]     delete in 7 days, or cancel that
shl server add NAME URL [--default] | remove NAME | list | default NAME
shl auth login [SERVER] [--no-browser | --with-token | --username U]
shl auth status [SERVER]
shl auth logout [SERVER]
shl auth list
shl key add [PATH] [--title T] [--remote R | --server S]
shl key list [--remote R | --server S]
shl key remove ID|FINGERPRINT [--remote R | --server S]
```

The global jj options apply to every command: `-R/--repository`,
`--ignore-working-copy`, `--at-operation`, `--config`, `--color`, and the
others listed by `shl help`.

## Projects and servers

A **project reference** (`PROJECT`) names a project on a server:

* a URL, e.g. `https://shelter.example.com/alice/project`, of the form
  `http(s)://host[:port][/prefix]/{owner}/{name}`;
* `ALIAS:PATH`, the project `PATH` on the server alias `ALIAS`, e.g.
  `work:alice/project`;
* `PATH` alone, `owner/name`, on the default server.

A project path has exactly two segments, `owner/name`. A subproject, such as a
project's wiki, has the path `owner/name+wiki`; in a URL its `+` may also be
written `%2B`. You can't create a subproject with `project create`, or move
one with `project edit --path`. A maintainer sets up a project's wiki on its
Wiki tab.

`shl clone` clones into a directory with the name of the project, unless you
give it a `DEST`. For a subproject the `+` becomes `-`, so
`shl clone nea/shelter+wiki` clones into `shelter-wiki`. Cloning a project
leaves its wiki out, and tells you the command that clones it.

A `TARGET` is the name of a Shelter remote of the workspace, or a project
reference. Without one, `project` commands use the workspace's default
remote: the only Shelter remote, or `origin` when there are several. `fetch`
and `push` pick their remote the same way unless `--remote` is given. jj's
`git.fetch` and `git.push` settings don't apply.

`project list` takes a `SCOPE`: a server alias, an owner on the default
server, `ALIAS:owner`, or a URL of a server or of an owner on it. Without
one, it lists the default server, or else the server of the workspace's
default remote.

### Server aliases

`shl server` manages aliases in `$SHELTER_SERVERS`, or `servers.toml` in the
`shelter` directory of the platform config directory (`~/.config/shelter/`
on Linux):

```toml
default = "work"

[servers.work]
url = "https://shelter.example.com"
```

The first server added becomes the default; `shl server add --default` and
`shl server default NAME` change it. Aliases work in project references and
with `shl auth`.

## Remotes

Shelter remotes are stored in `.jj/repo/shelter/remotes.toml`, separate from
Git remotes:

```toml
[remotes.origin]
url = "https://host/prefix/alice/project"   # as given, never contains credentials
server = "https://host/prefix"              # discovered server root; API = {server}/api/shelter/v1
path = "alice/project"
project-id = "<hex>"
default-bookmark = "main"
max-pack-size = 1073741824
max-inline-pack-size = 8388608
op-seq = 42                                  # newest server operation seen here

[[remotes.origin.restores]]                  # one for each restore of the server from a backup
id = "<hex>"
op-seq = 40                                  # the last operation in that backup

[[remotes.origin.earlier]]                   # what was known before a fetch that noticed one, if `jj undo` brings
refs = "<hash>"                              # the refs of then back
op-seq = 41

[remotes.origin.object-format]
name = "git"
object-id-length = 20
change-id-length = 16
root-commit-id = "<hex>"
root-change-id = "<hex>"
empty-tree-id = "<hex>"
```

### Discovery

`remote add`, `remote set-url`, `clone` and the `project` commands find the
server root and the project path from the project reference's URL:

1. URLs with a user name or password, a query or a fragment are refused.
   Store credentials with `shl auth login` instead.
2. For a URL path `s1/…/sn` (n ≥ 2), the last two segments `s(n−1)/sn` are
   the project path and `{origin}/s1/…/s(n−2)` the server root. The CLI
   checks `GET {root}/api/shelter/v1/info`; the server must list API
   version 1.
3. `GET` on the project records its `project-id`, object format, default
   bookmark and the server's pack limits. `remote add` and `set-url` need an
   existing project.

`shl project create PROJECT` creates the project. Inside a jj workspace the
project gets the workspace's object format and is added as the Shelter
remote `--remote NAME` (default `origin`), which must not exist yet.
Elsewhere it gets the default format (Git, SHA-1) and no remote is added.

### Rules

* A remote name consists of letters, digits, `.`, `_` and `-`, works in a Git
  ref (not `..` or `x.lock`), and is not `git` or the name of a Git remote in
  the backing Git repository. Both would
  share the `name@remote` bookmarks and the Git refs `refs/remotes/<name>/`.
  `fetch` and `push` refuse to run while such a collision exists.
* `remote set-url` runs discovery again. If the new project has the same
  `project-id`, the remote-tracking bookmarks are kept. Otherwise they are
  removed in one jj operation, together with their Git refs, and the command
  says so.
* `remote remove` removes the remote-tracking bookmarks and their Git refs
  in a jj operation first, then the entry in `remotes.toml`.
* Every `fetch` and `push` compares the local object format with the
  recorded one, all six fields, and stops on any difference.
* `fetch`, `push`, `proposal` and `ci run` send the recorded `project-id`, and
  the server refuses them if another project has taken the path since. Nothing
  is uploaded, and nothing changes here.
* `clone`, `remote add` and `project create` set the revset alias `trunk()` in
  the repository's jj config to the default bookmark of the remote, so its
  commits are immutable. `remote add` and `project create` leave a `trunk()`
  alone that you have set, or that finds a commit already. The alias follows
  when the default bookmark changes, and goes with `remote remove`. If the
  config can't be written, there is only a warning.
* `fetch`, `push` and `proposal` notice when the default bookmark was changed on
  the web, and record it.

### Editing, moving and deleting projects

```sh
shl project edit --description "CLI tools" --default-bookmark trunk
shl project edit --path acme/tools          # move to …/acme/tools on the same server
shl project delete old --yes                # in 7 days; `old` is a remote name
shl project delete old --cancel             # keep it after all
```

* `project edit` and `project delete` through a remote act only on the
  project the remote recorded: they send its `project-id`, and the server
  refuses with `project_id_mismatch` if another project has taken the path
  since. Given a project reference instead, they first read the project's ID
  from the server.
* Only the project's owner or a server admin can move it. A rename under the
  same owner is also in the project's settings on the web.
* A move keeps the project's ID, refs and operation log. Afterwards, every
  Shelter remote of the current workspace that recorded the project at its
  old path and ID points to the new path, keeping its remote-tracking
  bookmarks. Other clones keep using the old URL, which now answers
  `project_not_found`; `shl remote set-url NAME NEW_PROJECT` re-points them
  without losing bookmarks, because the project ID is unchanged.
* The project's subprojects, such as its wiki, move with it. Clones of a
  subproject need `shl remote set-url` too.
* An edit of the default bookmark is recorded in the matching remotes too.
* A description has at most 2,048 bytes.
* `project delete` schedules the permanent deletion of the project in 7 days
  and prints the date, like the Danger zone of the project's settings on the
  web. It needs a project maintainer. Until then the project works as before,
  and `project delete --cancel` or the web settings cancel the deletion, also
  one that the other scheduled. Running `project delete` again prints the date
  and doesn't change it. Nothing deletes a project at once.
* `project delete PROJECT+wiki --cancel` keeps the wiki only as long as its
  project stays: a wiki is deleted with its project, whose own deletion
  `project delete PROJECT --cancel` cancels.
* `project delete` asks you to type the project path, and names the
  subprojects that go too, such as its wiki. Without a terminal it
  requires `--yes`. Once the deletion is due, the history is gone from the
  server for everyone.
  Remotes pointing at the project are kept and the command lists them;
  remove them with `shl remote remove`.
* An older server deletes a project at once. `project delete` refuses to ask
  such a server, which doesn't advertise the `scheduled-deletion` capability.
  An older `shl` schedules the deletion on a new server too, but prints
  `Deleted project …` as if the project were gone, and has no `--cancel`.
* A project created later at the same
  path has a new ID, so `remote set-url` treats it as a different project
  and `project edit`/`delete` through the old remote refuse it.

### Collaborators

```sh
shl project collaborators invite bob --role maintainer   # default role: contributor
shl project invites accept alice/demo                    # as bob
shl project collaborators role bob admin
shl project collaborators remove bob
shl project collaborators leave alice/demo
```

* The rules are those of the project's settings on the web. Maintainers list
  the people; only project admins invite, remove, and change roles. For
  anyone else the server answers `forbidden`, and `project_not_found` if they
  can't read the project.
* An invite gives no access before the user accepts it, with `shl project
  invites accept` or on their home page. `invites list` shows yours, also
  those to private projects.
* `role` and `remove` work on an open invite too: they change the role it
  offers, or cancel it.
* Everyone but the owner can leave, whatever their role. `leave` asks first,
  and requires `--yes` without a terminal.
* Whoever leaves or is removed is unassigned from the open issues of the
  project and its wiki.
* A wiki has the people of its project; name the project instead
  (`follows_parent`).
* Through a remote, they act only on the project that the remote recorded, as
  `project edit` does. A server that doesn't check this yet ignores it.
* These commands use the REST API under `<server>/api/v1`.

## Credentials

Cloning, fetching, and reading a public project work without an account.
Every other request to a Shelter server needs a signed-in user. `shl` sends
the credential of the server on each request, if it has one.

```sh
shl auth login work                                         # a server alias; signs in through the browser
shl auth login work --no-browser                            # prints the page and code only
shl auth login https://shelter.example.com --with-token     # reads an API token from stdin
shl auth login https://shelter.example.com --username alice # Basic, asks for a password (for a proxy)
shl auth status work                                        # checks that the server accepts the credential
shl auth list
shl auth logout work                                        # also revokes the token of a browser sign-in
```

Without `SERVER`, `login`, `status` and `logout` use the default server.

* `login` without flags uses the device authorization grant (RFC 8628) of
  the server, client `shl`: it prints the verification page
  (`<server>/device`) and a code like `WXYZ-1234`, opens the page with the
  code filled in in your browser (skip with `--no-browser`), and waits until
  you approve the CLI there while signed in. The server then issues an API
  token (90 days), which is stored as a bearer token.
* `--with-token` reads an API token instead, e.g. one an operator issued
  with `shelter-server token create --user <login>`.
* With `--with-token` or `--username`, the secret is read without echo on a
  terminal. Otherwise it is the first line of stdin, so scripts can pipe it
  in.
* `status` sends an authenticated request (`GET …/api/shelter/v1/info`) and
  reports whether the server accepts the credential; it fails when there is
  none or the server answers `401`.
* Credentials are stored in `$SHELTER_CREDENTIALS`, or in
  `credentials.toml` in the `shelter` directory of the platform config
  directory, with mode 0600.
* Entries are keyed by server root URL. A request uses the entry with the
  longest key that is a prefix of the request URL, on a `/` boundary.
* `SHELTER_TOKEN` overrides the file with a bearer token, for every server.
* A bearer token is sent as `Authorization: Bearer …`, a user name and
  password as `Authorization: Basic …`. The server accepts an API token as
  the Basic password too (that is how `git` sends it), but only on the
  protocol: `shl pr`, `shl key`, `shl project collaborators` and
  `shl project invites` use the JSON API, which takes a bearer token only, so they need `login` without `--username`. A Basic password
  that is not a token is for an authenticating proxy in front of the server.
* `shl` follows redirects itself and sends the credential only to URLs under
  the server root, so a redirect to another origin (or another path on the
  same host) gets no `Authorization` header. The clone redirect
  (`…/fetch` → `…/clones/{hash}`) stays under the root and keeps it.
* A `401` fails the command with a hint to run `shl auth login <server>`.

## Signing

A project can require that commits landing on its default bookmark
("trunk") through a direct push are signed with a verified key. A signed
commit is **verified** when its SSH signature is valid and was made by a
public key registered to an active Shelter user; it is then attributed to
that user. Commits that Shelter signed itself, such as signed changes that a
merge rebased, count too, as long as those who signed the original changes
still do, and unless the project accepts only users' keys. The
committer's email doesn't matter. Only SSH signatures (jj's
`ssh` signing backend) can be verified; OpenPGP and X.509 signatures count
as unverified.

To sign with jj and register the key:

```sh
jj config set --user signing.behavior own
jj config set --user signing.backend ssh
jj config set --user signing.key ~/.ssh/id_ed25519.pub
jj config set --user git.sign-on-push true   # sign unsigned commits of yours on push
shl key add                                  # registers jj's signing.key
```

When a push to trunk is refused because its commits aren't signed with a
verified key (`unsigned_commits`), `shl push` prints the server's message (it
names the commits) and these steps as a hint. Re-sign the commits
(`jj sign -r <revset>`) and push again.

### `shl key`

`shl key` manages the signing keys of your account on a server
(`/api/v1/user/signing-keys`).

* `key add [PATH]` registers a key, and signs a challenge of the server with it through
  `ssh-keygen` (or jj's `signing.backends.ssh.program`) to prove that you hold it. It asks for
  a passphrase or a touch if the key needs one. PATH is a private key file, or a public key
  file whose private key is next to it or in the SSH agent.
  Without PATH it uses jj's settings: `signing.backend` must be `ssh` and
  `signing.key` set, either the key itself or an absolute path (`~/`
  expanded) to a public or private key, as for jj. `--title` defaults to the
  key's comment. A key registered by anyone already fails with `key_exists`. The server's
  public URL must be the one that `shl` uses: a key isn't signed for another server.
* `key list` prints the fingerprint (`SHA256:…`), type, title and date
  added of each key.
* `key remove` takes a key's ID or fingerprint.
* The server is that of `--remote R` (a Shelter remote of the workspace), or
  `--server S` (an alias or URL). Without either, it is the server of the
  workspace's default remote (the only one, or `origin`), else the default
  server.

## CI

`shl ci` is not jj's default alias `ci` for `commit`: use `shl commit`. An alias
`ci` in your own config has no effect in `shl`, and jj warns about it.

### Scratch runs

`shl ci run` checks a commit, `@` by default, without a bookmark or a
proposal:

```sh
shl ci run                         # the working copy
shl ci run -r 'xyz' --effects      # and a dry run of its effects
shl ci run --detach                # don't wait
```

* It uploads the commit and its unpublished ancestors, starts the run, prints
  the link to its page, and then the build log as it grows. It ends with exit
  code 0 only if the run passed. Ctrl-C stops watching; the run goes on.
* Commits need no description. One in `git.private-commits` is refused, as on
  a push, unless you pass `--allow-private`.
* `--effects` runs the commit's push effects after its checks passed, as a dry
  run: nothing outside changes, and the requests they would send are listed.
  `--effect NAME` runs only that one.
* The server refuses a run that no CI runner can take (`no_runner`).
* A run is kept for 7 days. The next run of the same change replaces it. You
  can have runs of 20 changes in a project, and 64 MiB in them; `shl ci delete
  RUN` deletes one, and stops it if it is running.
* Only you and the project's maintainers see the run and its commit. The page
  of a run also edits its files and runs the result, and makes a proposal of a
  run that passed.

To bring the commit of a run back, for example after edits in the browser, use
the command that its page copies:

```sh
shl fetch --commit <commit-id> && jj restore --from <commit-id>
```

`shl fetch --commit` takes full commit IDs. The commits stay hidden: the log
doesn't change, but their IDs work in every command.

### Failed jobs

`shl ci inspect JOB` prints what failed, with the end of each log, and the
right hash of a source whose hash is wrong, if CI is certain of it. An empty
list doesn't mean that all hashes are right. `shl ci debug start JOB` opens a
VM in the state of the failure and prints a session ID for the other commands:

* `exec`, `read`, `write` and `ls` work in the VM, `rebuild` runs the flake's
  checks, or the given outputs, offline, and `shell` attaches your terminal.
  `list JOB` shows the sessions you have open, and `stop` ends one.
* `checkpoint` saves the state of the VM, and `reset` goes back to one, or to
  the failure.
* `diff` shows the edits in the VM's `/workspace`. `apply` writes them to your
  working copy: all of them, or none if a file differs from what the VM started
  from or can't be written. It never writes into `.git` or `.jj`, or through a symlink.
* `promote` starts a scratch run of the edits.

Outside the project's repository, name it with `--project PROJECT` or
`$SHELTER_PROJECT`, over which `--remote` wins. A debug token (`shld_…`), which works for one job only, goes
into `$SHELTER_DEBUG_TOKEN`. There is also `--token`, but `apply` refuses it,
since the operation log would record it.

`shl ci bisect --good REV` finds the commit that broke a check, or with
`--max-closure-delta` or `--no-cve` the one that grew the closure or brought in a
CVE. It ends with exit code 0 only if it found one.

### Exit codes and output

* `ci debug exec` and `ci debug shell` end with the exit code of the remote
  command, and 124 if it ran out of time. `ci debug rebuild` ends with 1 if the
  build failed. `--json` doesn't change the exit code.
* On a terminal, output of a server or a VM is printed without control
  characters and escape sequences, except in `ci debug shell`. Redirected output
  is unchanged, so `shl ci debug diff SESSION > fix.patch` gives the exact diff.

## Sites

If the server [hosts sites](operations.md#hosted-sites) and a project has one, `shl site` shows and
changes what it has online:

```sh
shl site status        # its address or custom domain, its deployments, and the previews
shl site rollback      # puts the deployment before the current one online
shl site rollback 12   # puts deployment 12 online
shl site deploy        # builds trunk again and puts its site online
shl site log           # the newest output of the app that is online
shl site log 12        # that of deployment 12
shl site log --preview 7      # that of the preview of proposal 7
shl site restart --preview 7  # stops that app and ends its pause; its next visitor starts it
shl site restart --force      # ends an app that has been storing its data for over 10 minutes, without the rest of it
shl site rollback 12 --data-before      # deployment 12 with the data from just before a newer version got it
shl site data status                    # how much the app stores, and its backups
shl site data backup                    # makes one now
shl site data restore abak_…            # gives the app the data of a backup
shl site data download abak_… data.tar.zst  # its files
```

* Everyone who can read the project can use `status`. The others need a maintainer, but for `log`: it needs a
  role in the project, and the right to see the output of the checks of that commit.
* `log` and `restart` are for [apps](operations.md#apps). On a terminal, `log` leaves out what would act on
  it, such as escape sequences.
* A rollback holds until a push changes the site, or until someone runs `deploy`.
* An app that [stores data](operations.md#stored-data) is tried on a copy of that before a rollback or a restore,
  which can take some minutes. `--untried` leaves that out. A rollback keeps the data of today, unless you say
  `--data-before`. Deleting the data and changing its size work on the web only.
* `deploy` starts the checks of trunk and doesn't wait for them. It works with an unchanged site too.
* `status` also says why a deployment failed, or why no runner can build the site. It lists the previews of
  proposals, also if production is off.
* `shl proposal view` shows the address of a proposal's preview. Approving a preview, publishing
  private inputs, custom domains, and switching hosting on or off work on the web only.

## Nix

`shl dev` enters the development shell of a flake, and `shl nix run` runs a
package or app of one:

```sh
shl dev                               # the flake in this directory
shl dev alice/project                 # a project, without cloning it
shl dev alice/project#ci --rev v1.2   # an output, at a bookmark, tag, or commit
shl dev -- cargo test                 # a command in the shell
```

* A `TARGET` is a local path or a project reference. An existing local path
  wins over a project of the same name. `--rev` needs a project.
* `shl` gives Nix your stored credentials for the server, so projects that only
  members can read work too. `git` gets them for the server's URLs only.
  Downloads read a netrc file, which starts with an entry for the server's host
  and goes on with the content of the `netrc-file` that Nix is configured with.
  An entry covers every port and path of its host, so for a server below a path
  (`https://host/shelter`) there is none, and downloads aren't signed in.
* The files with the credentials are private, and are deleted when Nix ends or
  `shl` is stopped. They don't appear in the environment of the shell.
* The project's binary cache is offered to Nix (skip with `--no-cache`). The Nix
  daemon uses it only if you are a trusted user, or the cache is in its
  `trusted-substituters`. Otherwise Nix says that it ignores the setting, and
  builds instead.
* The command ends with the exit code of Nix, which for `-- COMMAND` is that of
  the command. Ctrl-C goes to that command, and `shl` waits for it.

`shl nix eval ATTR_PATH` evaluates an attribute of the project's flake on the
server, offline, and prints it as JSON.

`shl mcp` connects a coding agent to the server's MCP tools with your
credentials, or with a debug token in `$SHELTER_DEBUG_TOKEN`. Requests run at the
same time, so the agent can go on, ping, or cancel one while a VM boots.

## Behaviour

### Snapshotting

Like every jj command, `shl fetch` and `shl push` first snapshot the working
copy into `@`, honouring `snapshot.auto-track` and
`snapshot.max-new-file-size`. Stale working copies are handled as in jj
(`jj workspace update-stale`). `--ignore-working-copy` skips snapshotting
and working-copy updates.

### Several commands at once

Commands talk to the server first. Then they take `.jj/repo/shelter/refs.lock`,
load the repository and snapshot the working copy again, and record the outcome
in what other commands and your editor made of it meanwhile. If another command
has recorded a newer state of the server while a fetch was loading, the fetch
asks the server again, so refs never move back.

`--no-integrate-operation` is refused by the commands that change Git refs,
`remotes.toml` or the server, since no jj operation holds those.

### Fetch

`shl fetch` writes the server's bookmarks as Git refs
`refs/remotes/<remote>/<name>`, then imports them with jj's own Git import.
Bookmarks therefore behave as with `jj git fetch`, except that local work leaves
a branch only if that branch was rewritten or merged (see below):

* `name@origin` is updated for every bookmark and tag.
* **Tracked** bookmarks are merged into your local bookmarks. If both moved,
  the local bookmark becomes **conflicted**, which you resolve with
  `jj bookmark set`.
* New remote bookmarks are **untracked** unless they match
  `remotes.<name>.auto-track-bookmarks`, or are the default bookmark of a
  fresh clone. Tags are tracked.
* Commits that disappeared from the remote are **abandoned** unless
  `git.abandon-unreachable-commits = false`.
* Commits **rewritten** on the remote (same change ID, new commit) are
  recorded as rewrites, so your local descendants are **rebased onto the new
  versions**. This needs `git.record-synthetic-predecessors` and
  `git.abandon-unreachable-commits`, both on by default.
* A rewritten commit **stays**, and your work on it too, unlike with
  `jj git fetch`, in these cases:
  * A bookmark that you track still has it. For example, `feat` was merged into
    `main` by fast-forward and then amended, or `feat2` is stacked on `feat`,
    which was merged and deleted.
  * Another bookmark or a tracked proposal still has it, and the new version
    isn't on the default bookmark.
  * A local bookmark that is ahead of the one it tracks would leave that, or get
    commits that another bookmark has or had before the fetch.

  `shl fetch` says so in one line if `@` is on such a commit. `jj rebase` moves
  your work when you want that. If a change landed on several bookmarks, your
  work goes to the version on the default bookmark.
* `jj evolog` links each fetched rewrite to the version it replaced, if
  `git.record-synthetic-predecessors` is on (the default).
* Remote tags have no Git refs. Shelter applies them itself in the same jj
  operation, with the same tracking, merging and abandoning rules. A commit
  that only a tag brought in gets no evolog link.
* If `@` moved as a result, the working copy is updated.

`-b NAME` fetches only the named bookmarks, with a warning for one that doesn't
exist. Other bookmarks are left alone and are not treated as deleted. `--no-tags` skips tags. Tracked proposals
(see [Proposals](#proposals)) are fetched either way, unless the server
doesn't advertise the `proposals` capability: then they aren't requested
(nor untracked), with a warning.

Server bookmarks whose name is reserved for proposal refs (`pr-N`, or
`pr-N/...`, which would clash with the Git ref `refs/remotes/<remote>/pr-N`)
are skipped with a warning.

Objects are written as they arrive, with progress on stderr. An interrupted
fetch resumes from the last complete commit. It waits a second before that, then
twice as long each time, up to 30 seconds, and gives up after 6 attempts in a row
that brought no commit. The next fetch then goes on from the commits that arrived.
A clone that gives up is removed, like one of `jj git clone`. On a connection that
keeps failing, use `shl init`, `shl remote add` and `shl fetch` instead.

In a shallow clone of Git, `shl fetch` gets the history that Git left out if a
bookmark, a tag or `--commit` needs it.

### After a restore of the server

A server that was [restored from a backup](operations.md#after-a-loss) lost what came
after that backup. If your repository has something of it, from a push or from a fetch,
nothing of it goes:

* `shl push` fails, and says that the server was restored. Run `shl fetch` first.
* `shl fetch` says the same. All your commits, bookmarks and tags stay, and
  `name@origin` goes back to where the server has it now. After a `jj undo` of
  that, it says so again.
* The next `shl push` sends what the server lacks, as if you had never pushed it.
* If someone moved a bookmark meanwhile, yours becomes **conflicted**, as in any fetch.
  Merge or rebase, and set it with `jj bookmark set`.
* A proposal that the server lost is untracked, and its commits stay. Open it again with
  `shl pr --new`. Another proposal can have its number.
* A project that was created after the backup is gone as a whole, and `shl` says that it
  doesn't exist. Create it again: `shl remote remove origin`, then
  `shl project create PROJECT`, and `shl push` with the bookmarks that it had.

A repository that has nothing of what was lost is not affected.

### Git refs

* Shelter mirrors every remote-tracking bookmark of a Shelter remote, and
  every tracked proposal ref `pr-N@<remote>`, as the Git ref
  `refs/remotes/<remote>/<name>` in the backing Git repository.
* `fetch`, `push`, `proposal`, `remote remove` and `remote set-url` update
  these refs in the same jj operation that changes the bookmarks.
* In a colocated workspace, jj imports Git refs before each command and
  exports them after it. The mirrored refs keep that import from changing
  Shelter's bookmarks, and Git tools see them as remote-tracking branches.
* In a non-colocated workspace, the refs are internal. `jj git import` finds
  nothing to change after a Shelter command.
* Remote tags aren't mirrored, because Git has no remote tags.
* Shelter commands hold `.jj/repo/shelter/refs.lock` while they update the
  refs ([above](#several-commands-at-once)). A ref that was left behind by a
  command that was killed is put right by the next one.

### Network

* Connections time out after 15 seconds.
* A request that receives no data for 60 seconds fails. `$SHELTER_TIMEOUT` sets
  another number of seconds.
* An upload may take as long as it needs. It fails when the server takes no data
  for three times that long, or gives no answer within an hour after the
  upload.
* The server runs two uploads of a user at a time, and 16 fetches. `shl` waits for
  its turn, for 10 minutes or more.
* Requests identify themselves as `shelter-cli/<version>`.

### Push

Bookmark selection follows `jj git push`:

| Flag | Pushes |
| --- | --- |
| none | tracked bookmarks pointing into `remote_bookmarks(remote=<remote>)..@` |
| `-b PATTERN` | bookmarks matching the pattern (glob by default, any jj string pattern), including new ones and deletions |
| `-r REVSET` | bookmarks pointing into the revset |
| `-c REVSET` | a new bookmark on each revision, named by `templates.git_push_bookmark` (default `push-<change id>`) |
| `--named NAME=REVSET` | a new bookmark `NAME` on the revision |
| `--tracked` | every tracked bookmark |
| `--all` | every local bookmark, including new ones |
| `--deleted` | tracked bookmarks deleted locally, alone or added to `--tracked` or `--all` |

`-b`, `-r`, `-c` and `--named` can be combined. `--all`, `--tracked` and
`--deleted` can't be combined with them. A bookmark pushed with `-b` that
doesn't track any remote yet starts tracking this one.

`--dry-run` runs all checks of a push, and shows the bookmark updates and object
counts without uploading anything.

### Push safety

| Situation | `shl push` | `jj git push` |
| --- | --- | --- |
| The server moved the bookmark since your last fetch | Nothing is pushed: *"moved on the server … run `shl fetch` first"* | Same lease check |
| The server was restored from a backup, and lost something that you have | Nothing is pushed: *"was restored from a backup … Run `shl fetch`"* ([more](#after-a-restore-of-the-server)) | Nothing to push |
| One bookmark update is rejected | No bookmark is updated | n/a |
| A bookmark selected with `-b`, `-c` or `--named` is conflicted locally or on the remote | Error | Error |
| A bookmark selected with `-b`, `-c` or `--named` exists on the remote but is untracked | Error, hint `jj bookmark track NAME@REMOTE` | Error |
| The same with `-r`, `--tracked`, `--all` or the default | Warning, bookmark skipped | Warning, bookmark skipped |
| A bookmark selected with `-b` already tracks another remote and doesn't exist on this one | Error, hint `jj bookmark track NAME@REMOTE` (works right after `remote add`) | Same |
| A locally deleted bookmark without `--deleted` or `-b` | Warning, not deleted on the server | Same |
| A commit has no description | Refused unless `--allow-empty-description` (warning and skip for bulk selections) | Same |
| A commit has no author or committer (`user.name` and `user.email` weren't set) | Refused (warning and skip for bulk selections) | Same |
| A commit matches `git.private-commits` | Refused unless `--allow-private` (warning and skip for bulk selections) | Same |
| A commit has conflicts | Warning. Refused without `--allow-conflicts` when the bookmark is the project's default bookmark | Refused unless `--allow-conflicts` |
| A commit's jj metadata isn't reproducible from its Git object | Refused | Pushed, metadata lost |
| A commit adds a folder nested more than 512 folders deep, or a path longer than 4,096 bytes | Refused before anything is sent; the message names the commit and the folder or path | Pushed |
| A commit has more than 1,000 parents, or a conflict of more than 1,000 sides | Refused before anything is sent; the message names the commit | Pushed |
| `git.sign-on-push` is set | Your unsigned commits are signed before anything is sent (not on `--dry-run`), and stay signed if the push fails, so it can be repeated | Signatures are lost if the push fails |
| `-c`/`--named` and the push fails or is a dry run | No bookmark is created | Bookmarks may be kept |
| A bookmark name is reserved for proposal refs (`pr-N` or `pr-N/...`) | Refused with `-b`, `-c` and `--named`; skipped with a warning otherwise (`pr-N@<remote>` refs are skipped silently) | n/a |
| The push creates, moves or deletes the default bookmark, a deploy bookmark or, in a wiki, a bookmark that a release pins, and the project disallows direct pushes to it or you are not a project admin | Server refuses (`403 trunk_push_forbidden`); the message is shown with a hint to use `shl proposal` | n/a |
| The push deletes a bookmark that a release pins | Server refuses for everyone (`409 bookmark_pinned`); the message names the releases. A maintainer can give them another wiki version first | n/a |
| A commit landing on such a bookmark is not signed with a verified key, or is conflicted, under the project's trunk rules | Server refuses (`409 unsigned_commits` when a commit isn't signed with a verified key, else `409 trunk_rule`; the message names the commits); for signatures, a hint shows the jj signing setup and `shl key add` ([Signing](#signing)) | n/a |

Rewriting a pushed commit and pushing again is allowed, because the lease
still matches. This is the normal jj workflow.

Conflicted commits travel as jj conflicts, so collaborators can fetch and
resolve them.

Small pushes go out in one request after the `has` check. Larger pushes check
the leases first, then build and upload one pack after the other, of about 64 MiB
each. Only a commit that adds more than that needs a larger one, up to the
server's `max-pack-size`. Uploaded packs are remembered in
`.jj/repo/shelter/pending/<remote>.toml` for 24 hours, so a push retried after a
rejection or a dropped connection doesn't upload them again. A push uses such a
pack only if it would send every commit in it anyway, so it never publishes the
earlier version of a commit that you uploaded for a scratch run.

### Proposals

`shl proposal` (alias `shl pr`) opens and updates proposals (Shelter's pull
requests). Without a subcommand it proposes a stack: the target revision
(`-r`, default `@` if it has changes, else `@-`) and its ancestors that
aren't in the target bookmark (`--to`, default the project's default
bookmark) as last fetched, `BOOKMARK@<remote>` (not jj's `trunk()`). The
same base gives the title, body and change count, and `view`'s stack.

```sh
shl pr                    # open a proposal for the stack of @, or update its proposal
shl pr -b feature         # push bookmark feature and propose it
shl pr 42 -r @-           # update proposal #42 to @-
shl pr --new --cut @--    # another proposal, in two merge groups
shl pr --depends-on nea/api#41 --related '#12'   # link it to other proposals
shl pr list --mine
shl pr view               # the tracked proposal of @'s stack
shl pr checkout 42 --group 1
```

Which proposal `shl pr` updates:

1. A tracked `pr-N@<remote>` whose change is the target revision (rewritten
   or not) → update `#N` to the target. Otherwise, a tracked
   `pr-N@<remote>` whose change has a visible commit among the target's
   descendants (the target is inside the proposal, e.g. after `jj edit`ing
   or squashing into a change below its head) → update `#N` to that
   commit, the rebased head, not to the target, which would cut the
   proposal short. The status line says so.
2. Otherwise, a tracked `pr-N@<remote>` whose change is in
   `BOOKMARK@<remote>..TARGET` → update `#N`, extending it to the target.
3. Otherwise, a tracked `pr-N@<remote>` that shares another change with the
   stack, and whose own change is gone, e.g. since you squashed it into the one
   below → update `#N` to the target. It goes before rule 2 if the
   shared change is above the one that rule 2 finds, as in the upper one of two
   stacked proposals. `--new` skips rules 1 to 3.
4. No tracked proposal found → open a new anonymous proposal: the push
   safety checks run (empty descriptions, private commits, signing per
   `git.sign-on-push`, conflict warnings), the commits are uploaded as
   packs, `POST /api/v1/projects/{owner}/{name}/proposals` opens `#N`, and
   `pr-N@<remote>` is tracked at once.
5. A rule that finds several tracked proposals, or a proposal that shares a
   change with the stack while its own change still exists beside it → refused,
   naming them; pass `shl pr NUMBER` or `--new`.

The target bookmark is always the one that the output names, also when an admin
changes the project's default bookmark at the same moment.

Opening a proposal survives lost answers and local failures:

* Without `--new`, `shl pr` first looks for an open or draft anonymous
  proposal of yours into the same bookmark whose head is the commit it
  would propose and that isn't tracked here (an earlier `shl pr` whose
  answer was lost or that failed locally), and tracks it instead of
  opening another one. The same lookup runs when the create gets no answer
  (timeout, dropped connection); if it finds nothing, the error says to run
  `shl pr` again.
* If tracking a just-opened proposal fails locally, the output still says
  `Created proposal #N` and hints `shl pr fetch N`.
* If the server doesn't know a pack an earlier upload left pending
  (`unknown_pack`, e.g. after `remote set-url` to another host of the same
  project), the packs are uploaded again once, like `shl push` does.

Updates, options and subcommands:

* Updating `#N` is a compare-and-swap push of `pr-N` from `pr-N@<remote>`
  (like `shl push`, so an update that you haven't fetched, or whose fetch you
  have undone, makes it fail as stale); then `-t`,
  `-m`, `--draft` and `--cut` edit the proposal, and the new revision is
  printed. `--to` can't change the target of an existing proposal.
* `-b BOOKMARK` proposes a bookmark: it is pushed first when it differs from
  `BOOKMARK@<remote>`, with the checks of `shl push -b` (an untracked or
  conflicted `BOOKMARK@<remote>` is refused with the same hint), then a
  proposal is opened for it unless it already has an open or draft one
  (which the push updated). Proposing the target bookmark itself is
  refused before anything is pushed.
* The title defaults to the first line of the oldest change's description
  (an empty one is an error asking for `-t`); the body defaults to the rest
  of the description when the stack is a single change, else it is empty.
  The server refuses a title with line breaks, tabs or other control
  characters.
* `--cut REVSET` adds a cut point after each change the revset names,
  splitting the stack into merge groups.
* `--depends-on REF` links the proposal to one that must merge first, and
  `--related REF` to one that is only context. Both can be repeated, and
  work when a proposal is opened and when it is updated. `REF` is
  `owner/name#N`, or `#N` for a proposal of the same project, its parent, or
  its subprojects ([below](#proposals-of-a-wiki)). Put `'#N'` in
  quotes (or write `--depends-on=#N`): a shell reads a word that starts
  with `#` as a comment and drops it.
  * A link that the proposal already has in the same kind is left as it is.
    To change its kind, remove it on the proposal's page first.
  * The links come last. When one fails (say, the other proposal doesn't
    exist, or the link would close a cycle), the proposal stays, the other
    links are still added, each failure is printed, and the command fails.
* `view` ends with the links in both directions: `depends on`, `needed by`
  (another proposal depends on this one), and `related to`, each with its
  title, state and checks.
* `--dry-run` pushes nothing and changes nothing on the server: it prints
  what would be sent and the proposal that would be opened or edited.
* `--web` prints the proposal's web page,
  `<server>/<owner>/<name>/proposals/<N>`. The page of a wiki proposal is
  under the parent project.
* `list` shows the project's proposals, most recently updated first;
  `--mine` keeps yours (the server resolves `author=@me` to the caller).
  `view` shows a proposal's state, body, changes and merge groups; the
  unmerged groups are numbered from 1 (the next to merge), merged ones are
  marked `-`. It also lists the inputs that the proposal's `flake.lock` pins to
  projects on the same server: the proposal that each pinned commit belongs to,
  whether it merged, and the command that updates the pin if you have to.
* `checkout N` starts a new change (`jj new`) on the proposal's head, or on
  the tip of unmerged merge group `--group N` (1 is the next to merge, as
  numbered by `view`). An open anonymous proposal that isn't tracked (or
  whose commit is missing) is fetched and tracked first; a bookmark
  proposal's commits come with `shl fetch`.

Proposals use the REST API under `<server>/api/v1` with the remote's
credentials (`shl auth login`); errors show the server's code (e.g.
`bad_cut`). Every proposal command but `untrack` first checks that the
server advertises the `proposals` capability and refuses otherwise. Text
from the server is printed without control characters. Titles, names,
descriptions of projects and error messages stay on one line, without the
characters that change the direction of text; only the body of a proposal
keeps its lines and tabs.

An anonymous proposal `#N` lives on the server as the proposal ref `pr-N`,
which the server only sends to repositories that ask for it. Creating or
checking out a proposal tracks it; other proposals are opted into by hand:

```sh
shl pr fetch 42      # track proposal #42 and fetch pr-42
shl pr untrack 42    # stop tracking it
```

* `fetch N` fetches only `pr-N` (no bookmarks, no tags) and fails if the
  server has no such ref. Only open anonymous proposals have one; a
  proposal from a bookmark comes with `shl fetch`.
* A tracked proposal is the remote bookmark `pr-42@origin`, **untracked**
  in jj's sense: it never becomes a local bookmark, auto-tracking doesn't
  apply to it, and `shl push` never pushes it. Nothing else records that it is
  tracked, so `jj undo` and `jj op restore` apply to it too. It works in revsets
  (`jj log -r 'pr-42@origin'`, `jj diff --from pr-42@origin`) and keeps its
  commits visible. Unlike other untracked remote bookmarks, its commits are
  **mutable**: `shl` ships a default `builtin_immutable_heads()` of
  `trunk() | tags() | untracked_remote_bookmarks(~regex:"^pr-[1-9][0-9]*$")`,
  so authors can amend a proposal and `shl pr` it. Your own
  `immutable_heads()` (or `builtin_immutable_heads()`) still overrides it;
  plain `jj` keeps its own default.
* The exemption goes by name only: it applies to every untracked remote
  bookmark named `pr-N`, on **every** remote, Shelter or Git (a Git remote's
  branch `pr-12` fetched by `jj git fetch` is mutable under `shl` too), and
  to other people's proposals you fetched with `shl pr fetch` or
  `checkout`. Rewriting those only changes your copy; the server's `pr-N`
  moves only with `shl pr`, which the server allows for the author and
  maintainers.
* Every `shl fetch` asks for the tracked proposals of its remote. When the
  server rebased one, `pr-42@origin` moves and, as with bookmarks, `@` and
  your other descendants of the old commits are rebased onto the new
  versions (a commit that reappears on a bookmark fetched in the same
  operation, e.g. after a merge, counts too). Changes that the new version
  lacks are abandoned. What was on a change that a merge squashed moves onto the
  squashed commit, or stays if no bookmark has that any more, e.g. after a
  force-push.
* When the server no longer has `pr-42`, a fetch of all bookmarks (without
  `-b`) untracks it, removes
  `pr-42@origin` and its Git ref, and says whether it was merged or closed. The
  commits of a merged proposal are abandoned, and your work on them moves onto
  what the merge made of them (they stay if no bookmark has that here). Those of
  a closed one stay.
* What another ref still has stays by the same rules as with
  [bookmarks](#fetch). So local `main` and the work on it stay where they are when
  a proposal merges its commits into `release`.
* `untrack N` removes `pr-N@<remote>` and its Git ref. Commits of others that
  only it kept visible are abandoned unless
  `git.abandon-unreachable-commits = false`. Your own commits stay (those with
  your `user.email` as the author), and so do the commits below other work and
  working copies, including an empty `@` from `checkout`.
* `remote remove` and a `remote set-url` to another project forget the
  remote's tracked proposals.

#### Proposals of a wiki

A project and its subprojects, such as its wiki, number their issues and
proposals together, so `#N` names one of them. Each proposal still belongs to
one repository, and `shl pr` works on the repository of its remote:

* In a clone of `nea/shelter+wiki`, `shl pr` proposes to the wiki, and
  `shl pr list` shows the wiki's proposals only. In a clone of `nea/shelter`,
  both leave the wiki's out. The web page shows all of them in one list.
* `shl pr N`, `view N`, `fetch N`, and `checkout N` refuse the number of a
  proposal that another repository of the project has, and name that one:
  `proposal #7 is in nea/shelter+wiki, not in nea/shelter`.

### Configuration

`shl` loads jj's config exactly like `jj`: user config, repo-level config,
`--config` and `JJ_*` environment variables. Settings with an effect on
Shelter commands:

| Key | Effect |
| --- | --- |
| `user.name`, `user.email` | New commits and the operation log |
| `snapshot.auto-track`, `snapshot.max-new-file-size` | Which files the snapshot picks up |
| `revset-aliases` | `-r`, `-c`, `--named` and the default push revset |
| `remotes.<name>.auto-track-bookmarks` | Which new remote bookmarks fetch tracks |
| `git.colocate` | Whether `shl init` and `shl clone` colocate |
| `git.track-default-bookmark-on-clone` | Whether clone tracks the default bookmark |
| `git.abandon-unreachable-commits` | Abandon commits a fetch made unreachable |
| `git.record-synthetic-predecessors` | Record remote rewrites and their evolog links on fetch |
| `git.private-commits` | Commits that `push`, `proposal` and `ci run` refuse |
| `git.sign-on-push` | Sign commits before pushing |
| `templates.git_push_bookmark` | Bookmark names for `push -c` |

A Shelter remote and a Git remote can't share a name in one repository,
because both would use the same `name@remote` bookmarks and
`refs/remotes/<name>/` refs.

## Limitations

* Tags are fetched but not pushed.
* Only repositories with jj's Git backend (SHA-1) are supported, which is
  what `jj git init` and `shl init` create.
