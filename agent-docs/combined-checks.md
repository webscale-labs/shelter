# Combined Checks

Status: Design, from an experiment at commit `666aec3`. Only [C1](#c1-checks-that-need-nixpkgs) is implemented. It is step X1 of [wiki-and-links-plan.md](wiki-and-links-plan.md).

A proposal of `nea/web` that depends on `nea/api#41` can't pass its own check while `flake.lock` names the old `nea/api`. A **combined check** runs the same flake checks with the proposed `nea/api` in place of the locked one.

In short:

- It works in the existing sandbox, without giving it access to Shelter.
- A pass says that the proposals fit together. It must not open the merge gate, because the merged project still has the old `flake.lock`. In the experiment that broke trunk.
- After the dependency merges, the dependent proposal needs a commit that updates `flake.lock`, and its normal check of that commit.
- Two things must work first: a check that builds with a current nixpkgs, and a locked input that is hosted on the same Shelter. Neither does today.

## Answers

**Observed** means that it ran in the experiment [below](#the-experiment). **Inferred** means that it follows from the code or from Nix's rules and was not run.

### 1. Can the sandbox get the linked project's tree without access to Shelter?

Yes.

- **Observed:** The server exports the linked commit from its own storage and mounts it read-only beside the project. The check VM has only a loopback interface. `web` failed with the locked `api` and passed with the proposed one, and the other way round for a proposal that breaks it.
- **Observed:** It works through a second level (`web` → `api` → `core`), and when `web` also uses `core` directly.
- **Observed:** The linked project can have a GitHub input that `web` doesn't lock. This worked with the pins of both lock files in the fetch. **Inferred:** without them it fails, because the check has no network.
- **Observed:** The fetch step only accepts GitHub pins, so its commands need no change for this. **Inferred:** Fetching from Shelter in the fetch VM would be worse. It would need a token, and Playpen refuses private addresses, which many Shelter servers have.

### 2. How does an input name a Shelter project, and is a second kind of pin needed?

By the project's Git URL, and yes.

- **Observed:** `inputs.api.url = "git+https://shelter.example/nea/api.git"` works with Nix today. `flake.lock` records `type = "git"`, `url`, `ref`, `rev`, `narHash`, `lastModified`, and `revCount`.
- **Observed:** `ci_lock_pins.rs` skips this input, and the offline check then fails as soon as something uses it: `error: executing "git": No such file or directory`. This is so without any linked proposal.
- **Observed:** A second kind of pin fixes it. The server exports `rev` from its storage, the guest adds the tree to its store as `source`, and compares the hash with `narHash`. Nix then resolves the locked input from its store, with no fetcher cache and no network, and `self.rev` is right. The hashes matched for trees with an executable file and a symlink.
- **Observed:** `git+https://…?rev=<commit>&narHash=…` as the value of `--override-input` does not work offline, even if the tree is in the store. Nix trusts only a lock file that way.

### 3. Who updates `flake.lock`, and what checks the result again?

Today nobody does. The author can with the CLI, and the proposal's normal check covers the new commit.

- **Observed:** With the combined result stored as the required check, `merge-set` merged `api#1` and `web#1`, and the next trunk build of `web` failed: `attribute 'farewell' missing`.
- **Observed:** `nix flake update api`, pushed as a proposal, passed its normal check with the new pin. After it merged, trunk passed again.
- **Observed:** The lock file can be known before the merge. A script on the host wrote one that names the proposed commit. When the dependency merged without a rebase, `nix flake update api` produced the identical file. The check with the predicted file built the same derivation as the later check of the real one.
- **Observed:** When the dependency's trunk had moved, the merge rebased it. Its commit and its `narHash` both changed. So the final lock file is only known after the merge.
- **Observed:** A chain needs one update per level. After `core` and `api` merged, `nix flake update api` in `web` still took the old `core`, because `api`'s own `flake.lock` named it. Setting `api/core` in `web`'s lock file by hand works, but the next `nix flake update api` drops it again.

## Design

### Two results, not one

| | Required check | Combined check |
| --- | --- | --- |
| Question | Does this commit work as it is? | Do the proposals fit together? |
| Inputs | `flake.lock` of the commit | Proposed commits of the dependencies, the lock file for the rest |
| Merge gate | Yes, if the project requires checks | Never |
| Nix cache | Trunk builds publish | Never publishes |

The combined result needs its own table. Storing it in `proposal_ci_runs` would open the gate, as the experiment showed.

A proposal that needs the unmerged change has a failing required check until its lock file is updated. The page says so beside the result, so that nobody hunts for a bug: "Fails with the locked nea/api. Passes with nea/api#41."

### What is in the set

The set is the same as for **Merge with dependencies**: everything the proposal depends on, directly or through others, that has not merged. `related` links don't count. Each member is used at its latest head commit, drafts too.

A member replaces every input that names its project, at any depth:

1. Read the lock file. An input names a project if its locked reference has `type = "git"` and its URL is this server's public origin plus `/{owner}/{name}`, with or without `.git`.
2. For a member's project, replace the input, then continue with the lock file of the proposed commit, not the old one. Its inputs can differ.
3. Skip an input that follows another one, and replace its target instead. **Observed:** replacing `api/core` cut a `follows` in `web`. That gives a wrong result if the two trees differ.
4. A Shelter project that is not in the set stays as it is locked.

| Case | Result |
| --- | --- |
| A member with no matching input, such as documentation | It is listed as "Not an input of this flake". The check runs with the others. |
| No member has a matching input | There is no combined check. It would equal the required one. |
| A member that only another project uses, at a deeper level | It is replaced there. |
| Two proposals of one project, one on top of the other | The upper one is used. |
| Two proposals of one project that are not stacked | No run. The page names both, and one must be put on top of the other. |
| Another proposal of the same project | It is not an input. The page lists it, and it is only covered if this proposal is on top of it. |
| A closed member | No run, for the same reason that it blocks the merge. |
| A member that merged | It has left the set. If the lock file still names an older commit, the page asks for an update. |
| An input through a branch mirror, a tarball, or another host | No match. See [Decisions](#decisions-for-the-user). |
| A Git input with `submodules`, `lfs`, `exportIgnore`, or an unknown attribute | The check stops with a message, because its tree can differ from the exported one. |

### How it runs

Use a rewritten lock file, not `--override-input`, for the check itself:

1. The guest runs `nix flake lock --override-input … --output-lock-file` offline, with the linked trees as `path:` inputs. Nix resolves the graph, so Shelter never edits it.
2. The server replaces each `path:` entry with the real one: `type`, `url`, `ref`, `rev`, `narHash`, `lastModified` (the commit's time), and `revCount` (the number of commits up to it). It checks that nothing else changed.
3. The server puts this file in the exported copy of the proposal as `flake.lock`, and runs the ordinary check with the linked trees as pins.

The reasons, from the experiment:

- With `--override-input api path:…`, `self.rev` is missing in `api`, and `lastModified` is the time of the export, so it changes with every run. A check that uses either gives another result than the merged project.
- Evaluation, planning of the build inputs, and the check all need the same inputs. A lock file reaches all three. `--override-input` had to be added to the planning and the check separately, and `getFlake`, which the evaluator uses, has no such option.
- Step 1 followed by step 2 gave exactly the file that Nix wrote after the merge.

### What the runner must offer

The runner code may move out of this repository, so these are requirements and not changes to its files. The evidence is from `src/server/ci_dependencies.rs`, `src/server/ci_lock_pins.rs`, `src/server/ci_build_plan.rs`, `src/server/ci_guest.rs`, and `nix/ci-guest.nix` at `666aec3`.

| Need | Detail |
| --- | --- |
| **Pinned trees from the host** | A list of directory and `narHash`. The guest adds each to its store under the name `source` and refuses a hash that doesn't match. Needed for every check, evaluation, and baseline, not only for combined ones. |
| **A lock step** | Input: the source, extra read-only trees, and pairs of input path and tree. Output: the bytes of the new lock file, at most 1 MiB. It is offline and builds nothing. |
| **More GitHub pins** | The caller can add pins to the ones of the source's lock file, for the lock step. The runner validates them the same way. |
| **Clear refusals** | An input that is neither a GitHub pin nor covered by a pinned tree should be named before the VM starts. Today it fails inside Nix. |
| **Limits** | On the number, files, and bytes of all trees together, beside the ones per tree. |

Compared with the idea of extra read-only trees, input overrides, and pinned trees from the host:

- **Pinned trees** are the essential part.
- **Extra trees and overrides** are needed only by the lock step. An override for the check itself is too much: with a rewritten lock file it has no use, and it gives a less exact result.
- **Missing** are the new lock file as an output, and the additional GitHub pins. Without the pins, a linked project with a new input should fail (inferred).
- Finding the Shelter pins, the set, and `follows` stays in Shelter. The runner should not know what a project or a proposal is.

### When a result is current

A result belongs to the proposal's head commit and to the exact members. The key is the proposal, its head commit, and a hash over the sorted list of input path, project ID, and commit ID, plus the version of the runner. The row also keeps the readable list.

| Event | Effect |
| --- | --- |
| A push to the proposal | New key. A run is queued. |
| A link is added or removed, or a member closes or reopens | New key. A run is queued. |
| A push to a member | The result is **Outdated**. See the decision on when to run. |
| A member merges | The set changed. The result is outdated, and the lock file needs an update. |
| Trunk of a member moves | The result stays. It covers the proposed commit and not its rebased form. The check after the lock update covers that. |

- The key is computed when the page is read, so a result can't look current by mistake. Queueing is only a convenience.
- `shl pr --depends-on` opens the proposal first and adds the link after it, so the first check can start before the link exists. Adding a link must queue a run by itself. (Inferred from the order of the calls.)
- **Observed:** Nothing runs in `web` today when `api` changes. The queue only knows the project that was pushed to.

### Merging and the lock file

The merge gate stays as it is: the dependency must merge first, and the required check must pass for the exact commit.

**Merge with dependencies** can't finish such a set in one step. It changes like this:

1. The plan marks a proposal whose lock file names a member: "Needs a lock update after nea/api#41 merges". This is a planned stop and not an error, even if its required check fails now.
2. The set merges up to that proposal, and then stops. The proposal is listed under `not_tried` with the reason `lock_update_needed`.
3. The lock file is updated to the commit that merged, as a new commit on top of the proposal.
4. The required check runs for that commit. Then the user merges the rest.

A chain of three projects stops twice. Members that aren't inputs don't stop the set.

Who writes the commit in step 3:

- **First:** the page shows the commands, `nix flake update api` and `shl pr`. This works today.
- **Then:** an **Update flake.lock** button for the author and the project's maintainers. It runs the lock step with the merged commit, and Shelter adds and signs the commit (K1), like other commits it writes for users. A project that accepts only users' own signatures keeps the commands.

The new commit changes the last merge group, so that group needs a new approval if the project requires approvals. That is right: `flake.lock` decides which code runs.

Without a required check, nothing stops a merge with an old lock file. The page then shows a warning, in the plan too: "flake.lock still names nea/api before #41". It doesn't block, because some proposals work with both versions.

### Trust

The code of `nea/api#41` runs in a check of `nea/web`.

- **Secrets:** The VM has none. The source is read-only, and there is no network beside loopback (observed). The proposal's author can already run any code there, so linked code gains nothing new.
- **The result:** Linked code can make a check pass, for example by changing what a build helper returns. It can also write to the log and to the test results. This is one more reason that a combined result never opens the gate.
- **Signing keys and the Nix cache:** Keys stay on the host. Only trunk builds publish. Combined checks must never call the export or `publish_cache`, and the runner's result for them should have no outputs to publish. After the lock update, code of `nea/api` ends up in the cache of `nea/web`, signed by this server. That is the same as with a GitHub input.
- **Shared caches:** The cache of source bundles is keyed by the GitHub pins, and Nix verifies their hashes. Linked trees must not go into it. They live in the job's directory and are deleted with it.
- **Unmerged commits:** Shelter's Git endpoint serves a commit that no bookmark names, if one knows its ID (observed). A lock file can therefore pin a proposal that never merges. The page warns if a pinned commit is not in the history of any bookmark or tag of its project. The commit could disappear later.
- **Private projects:** They don't exist yet, and every signed-in user can read every project. When they come, a log, a store path, or an error message of `nea/web` can show code of a private `nea/api`. So the rule must be about the project and not about who looks at it:
  - A private project's tree is only used in checks of a project that it allows as a user. Its maintainers grant that. This holds for pins in `flake.lock` as well as for linked proposals.
  - Without the grant there is no run. The page says "Includes a proposal in a private project", without its name.
  - With the grant, a viewer who can't read `nea/api` sees the status, but not the log, the input's name, or the commit.

### Cost

The server has one VM slot for everything. In the experiment most checks of `web` took between 17 and 75 seconds, for a derivation that does almost nothing. A combined check comes on top of the required one.

- Combined checks run after trunk builds and required checks, and before on-demand evaluations.
- At most one is queued per proposal. A newer key replaces a queued one. A running one finishes, unless its proposal closed.
- At most 16 linked and pinned trees per run, with the present limits for each (64 MiB and 20,000 files), and 256 MiB together. At most 128 GitHub pins, as now.
- The time limits stay: 5 minutes for the check and 4 for each fetch.
- A run costs the project of the dependent proposal. A push to a popular dependency must not queue a run for every proposal that needs it.

### What the user sees

- **Linked proposals card:** under the dependencies, one line: "Checked together: passed", "failed", "running", "outdated", or "not run", with a link to the Checks tab.
- **Checks tab:** a second entry, **With dependencies**, beside the normal check. It lists each member with its commit and the inputs it replaced, then the log. An outdated result stays readable and says which member changed. The author and maintainers get **Run again**.
- **Merge status:** the dependency entry says what happens next: "Merges after nea/api#41. Then update the input api in flake.lock."
- **The same check on the user's machine**, ready to copy. This works for unmerged commits too (observed), and needs the netrc entry that the Flake page describes:

  ```sh
  nix flake check --override-input api "git+https://shelter.example/nea/api.git?rev=<head of nea/api#41>"
  ```

- **REST:** `GET proposals/{n}/combined-check` and `POST` to run it, relative to `/api/v1/projects/{owner}/{name}`, with the same as RPCs. `shl pr view` shows the status.

## Decisions for the user

| # | Question | Recommendation |
| --- | --- | --- |
| 1 | Can a combined pass count as the required check? | **No.** It checks a state that no merge creates, and it let a broken trunk through. |
| 2 | Who updates `flake.lock` after the merge? | **The author with the CLI first, then Shelter on a click.** Not automatically: it changes a proposal that people reviewed. |
| 3 | Does **Merge with dependencies** wait for the new check and continue by itself? | **No, it stops.** Continuing needs merges in the background, on behalf of a user who has left. That deserves its own design. |
| 4 | Does a push to a dependency run the checks of all its dependents? | **No.** Mark them outdated, and run on demand. Run automatically only for a push to the proposal itself or a change of its links. Reconsider this with more than one VM slot. |
| 5 | Can a private project's code run in the checks of another project? | **Only if its maintainers allowed that project.** Decide it together with private projects. Until then there is nothing to build. |
| 6 | Is there a setting that maps an input to a project, for inputs through a mirror such as `github:nea/api`? | **Not at first.** Show "Not an input of this flake", and add the setting if people run into it. |

## Steps

### C1: Checks that need nixpkgs

Implemented: the first two with the move of the runner to Playpen's `playpen-nix`, the third in `src/server/ci.rs` (`Checkout::has_flake`). These were defects in the checks and not part of the feature. With the guest of the experiment (Nix 2.34.8), no check that built something from the tested nixpkgs passed:

- `nix derivation show` writes a new JSON format there. The plan of the build inputs refused it with `derivation graph is incomplete`, nothing was fetched, and the offline build failed.
- After that, the plan refused the graph with `two derivations claim the same output path`. That is normal in nixpkgs: two derivations can download the same source.
- A proposal check in a project without a `flake.nix` failed, while its trunk build passed with "no packages or checks to run".

**Done when** a proposal check of a flake with a `runCommand` of a current nixpkgs passes in the real sandbox. Tests cover both JSON formats, a source that is only available as a pinned download, two derivations with the same fixed output, and a project without a flake.

### C2: Shelter inputs in `flake.lock`

- Find the Shelter pins of the lock file, export them, and give them to the runner as pinned trees. This applies to proposal checks, trunk builds, their baseline, and evaluations.
- Refuse unknown attributes, missing hashes, and more trees than the limit.

**Done when** a flake with an input from the same server passes its check and its trunk build in the sandbox. Tests cover a nested input, a wrong `narHash`, a commit that doesn't exist, a deleted project, another server's URL, and the limits.

### C3: The combined run

- The set and its inputs, the lock step, the table, the queue, and the key.

**Done when** the cases of the experiment pass in the sandbox: a dependency that breaks the dependent, one that it needs, two levels, a new GitHub input, and an input that follows another. Tests cover every row of [What is in the set](#what-is-in-the-set) and [When a result is current](#when-a-result-is-current), that a combined pass leaves the merge gate closed, and that nothing is published to the Nix cache.

### C4: Page, REST, and CLI

- Everything in [What the user sees](#what-the-user-sees), with the RPCs, the REST calls, and `shl pr view`.

**Done when** these are checked in the browser, on a phone-width screen too: passed, failed, running, outdated, not run with each reason, and a member that is not an input. `rest_wire.rs` covers the types.

### C5: Merging a set with lock updates

- The planned stop, `lock_update_needed`, the warning about an old lock file, and the commands.

**Done when** tests cover a set that stops once, a chain that stops twice, a set whose members aren't inputs and that merges in one go, a dependency that was rebased by its merge, and a project without required checks.

### C6: Update `flake.lock` on a click

- Needs K1. `proposals/file_edit.rs` writes one file as a commit onto a proposal; the wiki editor uses it too.

**Done when** the commit's lock file is identical to the one that `nix flake update` writes for the same commit. Tests cover a moved source bookmark (`409 stale_state`), a caller who may not push, a project that accepts only users' signatures, and an anonymous proposal.

C1 and C2 are useful without the rest. C5 is useful without C6.

## The experiment

Run on 2026-12-22 on x86-64 Linux with `/dev/kvm`, at `666aec3`, with the real Playpen VMs, jail, and egress rules. All data was temporary.

### Setup

```sh
nix build .#ci-guest.vmm .#ci-guest.image --no-link --print-out-paths   # SHELTER_CI_VMM, SHELTER_CI_IMAGE
npm run build -- --profile dev
target/debug/shelter-server --data /tmp/x1/data --listen 127.0.0.1:7693 --origin http://127.0.0.1:7693
```

The projects are `demo/core`, `demo/api`, `demo/docs`, and `demo/web`. Each was pushed with `shl project create` and `shl push -b main`, after `nix flake lock` with Nix 2.34.8 and a netrc entry for the server:

```nix
# demo/core
{ outputs = { self }: { lib.version = 1; }; }

# demo/api, which also has an executable file and a symlink
{
  inputs.core.url = "git+http://127.0.0.1:7693/demo/core.git";
  inputs.systems.url = "github:nix-systems/default";
  outputs = { self, core, systems }: {
    lib = {
      greet = name: "hello ${name}";
      systems = import systems;
      rev = self.rev or "none";
    };
  };
}

# demo/web
{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/c9fe7d12cd78d1adcd12dd15e24432dde5b155a0";
  inputs.api.url = "git+http://127.0.0.1:7693/demo/api.git";
  outputs = { self, nixpkgs, api }:
    let pkgs = nixpkgs.legacyPackages.x86_64-linux; in {
      checks.x86_64-linux.contract = pkgs.runCommand "contract" { } ''
        echo "web is checked against api rev ${api.lib.rev}"
        test "${api.lib.greet "web"}" = "hello web"
        touch $out
      '';
    };
}
```

| Proposal | Change | Depends on |
| --- | --- | --- |
| `core#1` | adds `lib.flavour = "core2"` | |
| `api#1` | adds `lib.farewell` | |
| `api#2` | renames `greet` to `salute` | |
| `api#3` | adds `lib.flavour = core.lib.flavour` | `core#1` |
| `web#1` | tests `api.lib.farewell` | `api#1`, `docs#1` |
| `web#2` | adds a README | `api#2` |
| `web#3` | tests `api.lib.flavour` | `api#3` |

Each was opened with `shl pr -r @ --depends-on demo/api#1` and so on.

### Throwaway changes

They were behind environment variables and are not in the repository. The host wrote this into the job's directory, which the guest sees read-only as `/dependencies`:

| Path | Content |
| --- | --- |
| `linked/N` | the head commit of a member, exported with `ci::export_source` |
| `overrides` | one argument per line: `--override-input`, the input path, `path:/dependencies/linked/N` |
| `pins/N`, `pins.list` | the trees of locked Shelter inputs, and lines of `N narHash` |

- The host walked the lock files as in [What is in the set](#what-is-in-the-set), but without skipping `follows`, and added the GitHub pins of the linked trees to the fetch.
- The guest got a script that runs after `shelter-ci-import-sources`:

  ```sh
  while read -r dir want; do
    path=$(nix store add --name source "/dependencies/pins/$dir")
    actual=$(nix path-info --json "$path" | jq -r '.[].narHash')
    [[ $actual == "$want" ]] || exit 125
  done </dependencies/pins.list
  ```

- `shelter-ci-check` passed the overrides on:

  ```sh
  nix flake check --offline --no-write-lock-file --no-update-lock-file "${overrides[@]}" --keep-going path:/source
  ```

- `shelter-ci-closure-plan` took the checks from `nix eval --no-write-lock-file "${overrides[@]}" path:/source#checks.x86_64-linux --apply 'builtins.mapAttrs (_: check: check.drvPath)'`.
- Both defects of [C1](#c1-checks-that-need-nixpkgs) were worked around: the new JSON was converted to the old form, and the rule on output paths was dropped.
- Checks were repeated by adding rows to `sandbox_jobs`.

### Results

**Unchanged server.** The first check of `web`, and every proposal of it:

```text
error: executing "git": No such file or directory
Failed to fetch git repository 'http://127.0.0.1:7693/demo/api.git'
```

A project with only nixpkgs as its input and one `runCommand` check failed too, on the unchanged guest image:

```text
Build dependency preparation failed; trying the build offline.
/bin/shelter-ci-closure-plan: exited with status 1
shelter-ci-closure-plan: derivation graph is incomplete
```

**With Shelter pins, with and without the linked trees:**

| Check | Locked inputs | With dependencies |
| --- | --- | --- |
| `web#1` | failed: `attribute 'farewell' missing` | **passed** |
| `web#2` | passed | **failed**: `attribute 'greet' missing` |
| `web#3` | failed: `attribute 'flavour' missing` | **passed** |

`api#2` passed its own check. Only the check of `web` shows that it breaks something.

```text
web#1  demo/api#1 at 1fa94109b50c: overrides api
       demo/docs#1 at c00e40f8619e: no matching flake input
       flake check --override-input api path:/dependencies/linked/0
       • Updated input 'api':
           'git+http://127.0.0.1:7693/demo/api.git?ref=refs/heads/main&rev=9d302112…'
         → 'path:/dependencies/linked/0?lastModified=1797932642&narHash=sha256-5Kl6w83e…'
       contract> web is checked against api rev none
       all checks passed!

web#3  demo/api#3 at cda839016b3b: overrides api
       demo/core#1 at efa452007336: overrides api/core
       all checks passed!
```

A repeated run of `web#1` had another `lastModified` (1797932767) for the same commit.

**A new GitHub input and `follows`.** Later, `api#5` added the input `github:nix-systems/x86_64-linux`, and `web#7` used `core` directly with `inputs.api.inputs.core.follows = "core"`:

```text
demo/core#2 at d4a5a1104c42: overrides api/core, core
• Updated input 'api/core':
    follows 'core'
  → 'path:/dependencies/linked/1?…'
• Added input 'api/only':
    'github:nix-systems/x86_64-linux/2ecfcac5…'
all checks passed!
```

**Inside the check VM,** during the check of `web#1`:

```text
network interfaces: /sys/class/net/lo
write /source: /source/x: Read-only file system
write /dependencies: /dependencies/linked/0/x: Read-only file system

--override-input api 'git+http://…/api.git?ref=refs/heads/main&rev=1fa94109…&narHash=sha256-5Kl6w83e…&lastModified=…&revCount=2'
  error: Failed to fetch git repository 'http://127.0.0.1:7693/demo/api.git?…'

nix flake check --no-build --reference-lock-file /tmp/new.lock path:/source      # names 1fa94109…
  derivation evaluated to /nix/store/2dmkj5v9hny1wvg7sawc4xvkzr0076yq-contract.drv
  all checks passed!

nix flake lock --override-input api path:/dependencies/linked/0 --output-lock-file /tmp/out.lock path:/source
  "locked": { "lastModified": 1797932767, "narHash": "sha256-5Kl6w83e…", "path": "/dependencies/linked/0", "type": "path" }
  "original": { "type": "git", "url": "http://127.0.0.1:7693/demo/api.git" }
```

**Merging.** `web` required checks, and the combined pass of `web#1` was stored as its check. `POST proposals/1/merge-set?dry_run=true` answered `ready: true`, and the merge landed `api#1`, `docs#1`, and `web#1`. The trunk build of `web` at `767c70ac` then failed with `attribute 'farewell' missing`.

```text
$ nix flake update api
  → 'git+http://127.0.0.1:7693/demo/api.git?ref=refs/heads/main&rev=1fa94109b50c295269157f74aace02fb213586e5'
equal to the lock predicted before the merge: True
```

This was pushed as `web#4`. Its check, with locked inputs only, passed and built `2dmkj5v9hny1wvg7sawc4xvkzr0076yq-contract.drv`, the derivation that the predicted lock file gave. The `path:` override had given `m391npzym0jla0xgn1iiazssvnxxh76a-contract.drv`. After the merge, trunk passed.

**A rebased dependency.** `api#4` was opened before `api#1` merged:

```text
proposed 8065be87…  sha256-aMnX+ZwiFnfQd4u7vo1Y0TKNYyRZ2Wiixh2ZfiXetFg=
merged   8c96ea01…  sha256-emuRSkdjLGKBW3xpyXQ5FlWtmTRZnhuPm9x+ggARNZI=
```

This also shows a limit of today's required check: it exports the proposed commit, and not the rebased one that lands.

**A chain.** `core#1` and `api#3` merged without an update of `api`'s lock file:

| `flake.lock` of `web` | Check |
| --- | --- |
| `nix flake update api` (`web#5`) | failed: `attribute 'flavour' missing` |
| then `nix flake lock --override-input api/core git+http://127.0.0.1:7693/demo/core.git` (`web#6`) | passed |

`api#3` passed its own check with the old `core` too. `nix flake check` doesn't evaluate `lib`, so it missed that `api`'s trunk was broken.

### Not proven

- A server with a public HTTPS address, and projects with a long history. Counting commits for `revCount` could be slow.
- The whole design in one run: the parts of the lock step ran, but the server didn't feed the rewritten file into a combined check. The `--reference-lock-file` run evaluated and didn't build; the build of the same derivation came from `web#4`.
- The lock step for a chain. The comparison of lock files covered one linked project.
- That a check fails without the GitHub pins of the linked project, and whether the lock step needs them too.
- Large trees, large dependency graphs, and many checks at once.
- Sources that are only available as a pinned download, with the new JSON format. The workaround left them out.
- Inputs with `dir`, `submodules`, or `lfs`, and `.gitattributes`.
- Private projects, and the button that updates the lock file.
