# Pinned Dependencies Across Projects

Status: Implemented, all [steps](#steps). It is step X1 of [wiki-and-links-plan.md](wiki-and-links-plan.md) and part of [nix-forge-plan.md](nix-forge-plan.md). The findings come from an experiment at commit `666aec3`. An earlier version of this page designed a separate **combined check**; the pin design below replaces it (decided 2026-12-26), and the experiment is kept because it shows why.

A proposal of `nea/web` that depends on `nea/api#41` pins the proposed commit of `nea/api` in its own `flake.lock`. Its author has to do that anyway to build `web` locally, because Shelter's Git endpoint serves a commit that no bookmark names. Locked Shelter inputs work in checks ([C2](#c2-shelter-inputs-in-flakelock)), so the proposal's ordinary required check tests exactly what it pins.

In short:

- There is one kind of result: the required check of the commit as it is. No second table, and nothing that could open the merge gate by mistake.
- Shelter recognises a pin to an unmerged proposal, warns while the pinned commit is in no bookmark or tag, and notices when the pin is older than the proposal's head.
- After the dependency merges, often rebased or squashed under a new commit ID, Shelter finds the merged commit by its jj change ID and updates the pin by itself. A project can turn that into a button instead.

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

The code, with its rules in the module comments:

| What | Where |
| --- | --- |
| Reads lock files, with bounds on `follows` chains and depth, for the server and the runners | `crates/shelter-proto/src/pins.rs`, `follows.rs` |
| Recognises and updates the pins of a proposal, and the queue of updates after a merge (`pin_bumps`, with `proposal_lock_pins` to find the dependents) | `src/server/proposals/pins.rs` |
| Replaces an input of `flake.lock` with everything below it, as Nix does | `src/server/flake_lock.rs` |
| Scheduled updates, and the hashes and counts of Shelter commits | `src/server/lock_update.rs` |
| Exports pinned trees into checks, and who may see their output | `src/server/ci_shelter_pins.rs` |
| Stops a set | `src/server/proposals/links.rs` |

### Why pins and not a combined check

The combined check ran the dependent's checks with the proposed dependency swapped in. The experiment showed that it answers a question no merge creates:

- A combined pass stored as the required check let `api#1`, `docs#1`, and `web#1` merge, and the next trunk build of `web` failed, because `web`'s `flake.lock` still named the old `api`.
- It needed a second result, its own table, its own key, its own queue, and a rule that it never opens the gate.
- It needed a lock step in the guest and a lock file rewritten by the server, because `--override-input` with a `path:` gives a wrong `self.rev` and a `lastModified` that changes with each run.

A pin has none of this. The lock file in the commit is what gets checked, what merges, and what trunk builds.

### Recognising a pin

When Shelter reads a commit's `flake.lock`, an input names a Shelter project if its locked reference has `type = "git"` and its URL is this server's public origin plus `/{owner}/{name}`, with or without `.git`. For each such input, Shelter looks up the locked `rev`:

| The pinned commit is | The page says |
| --- | --- |
| In a bookmark or tag of the project | Nothing new. It is an ordinary input. |
| In the stack of an open proposal, at its head or below | "Pins nea/api#41 (unmerged)", with a warning (below). |
| An older revision of an open proposal | "Pins an older version of nea/api#41", with the bump offer. |
| A revision of a proposal that merged | "nea/api#41 merged as `<commit>`", and the pin is updated (below). |
| A revision of a closed proposal | A warning: the pin names work that will not merge. |
| In no bookmark, tag, or proposal | A warning: the commit can disappear. |

The heads of revisions and merged groups are found by their commit ID, and every other commit by its change ID, also below a head and after a squash. When several proposals have the commit, an open one goes before a merged one, and that before a closed one. A bookmark that is only the source of a proposal counts as that proposal. The list is on the proposal's Nix impact card and on the Linked proposals card. If the proposal has no `depends_on` link to the pinned proposal, the page offers to add one.

A viewer who can't read the project sees "Pins nea/api, which doesn't exist or which you can't see", so a private project looks like one that isn't there.

### Warnings, not a gate

A pinned commit that is in no bookmark or tag gets a warning on the proposal and in the merge plan. It does not block the merge. Some projects merge such a pin on purpose, and the required check already shows that the commit works as it is. Pruning keeps proposal history pinned (`prune.rs`), so the commit stays readable while its proposal exists.

### Updating the pin

jj keeps the change ID when a commit is rebased or amended, and `proposal_merge_groups.merged_change_ids` records the original change IDs of every landed group (including squash merges, whose landed commit is `merged_head_commit_id`). That is what lets Shelter follow a pin:

1. **A push to the dependency.** `web#12` pins an older revision of `api#41`. Shelter shows "Pins an older version of nea/api#41" and offers **Update pin**. This one is never automatic, because the new revision may not be what `web#12` wants.
2. **The dependency merges.** The merge often rebases or squashes it, so its commit ID and `narHash` change (observed). Shelter matches the pinned commit's `change_id` against `proposal_merge_groups.merged_change_ids` to find the landed commit (`merged_head_commit_id`) and writes a commit onto `web#12` that updates the input to it, with all the inputs that the new commit locks below it. The commit is server-signed (K1) through `proposals/file_edit.rs`, like other commits Shelter writes for users. Its message names the proposal only if `nea/api` is as visible as `nea/web`.
3. **The check runs** for that commit as for any push. The merge group needs a new approval if the project requires approvals. That is right: `flake.lock` decides which code runs.

By default step 2 happens by itself, but not in the merge: that holds the lock of `nea/api`, and the update needs the one of `nea/web`. With both, two projects that pin each other could wait for each other forever. The merge records in its transaction that an update is due, and a task does it. If it fails, or the server stops, it is tried again for about an hour. The automatic update leaves alone:

- a pin of a part of a proposal that hasn't merged yet
- a pin that would move backwards
- a pin that the proposal has from its target bookmark, which gets the update there
- a nested pin such as `api/core`, which comes with the update of `api`
- a proposal whose source is a protected bookmark or the target of other proposals
- an input whose commit `flake.nix` itself names

 A project setting, **Pin updates: manual only**, turns it into an **Update pin** button for the author and the maintainers. A project that accepts only users' own signatures gets the button and the commands (`nix flake update api`, then `shl pr`), because Shelter can't sign for them.

A chain needs one update per level (observed). In `web` → `api` → `core`, updating `api#3`'s pin to the merged `core` makes a new revision of `api#3`. When `api#3` merges, `web`'s pin moves to the merged `api`, whose lock file now names the merged `core`. Shelter updates the levels in order, lowest first.

### Merging with dependencies

The merge gate stays as it is: the dependency must merge first, and the required check must pass for the exact commit.

**Merge with dependencies** merges up to the first proposal whose pin names a member that just merged, and stops there with the reason `pin_update_needed`. With automatic updates on, the update commit is already on its way and the user merges the rest after its check. A chain of three projects stops twice. Members that aren't inputs don't stop the set, nor does a pin of the commit that landed as it is. The plan says before the merge where the set will stop (`pin_update_after`).

### What the runner must offer

The runner code is in Playpen's `playpen-nix` and in `crates/shelter-runner`:

| Need | Detail |
| --- | --- |
| **Pinned trees from the host** | A list of directory and `narHash`. The guest adds each to its store under the name `source` and refuses a hash that doesn't match. Every check, evaluation, trunk build, and baseline gets them. Remote runners fetch the trees on their lease token. |
| **Clear refusals** | An input that is neither a supported pin nor covered by a pinned tree is named in the first lines of the log, with the reason: a host that isn't allowed (with the setting that allows it), another kind of input, an attribute like `submodules`, or a Git ref with characters like `#`. The check still runs, since not every output needs every input. A lock file that Nix wouldn't write, such as a pin without a hash, fails the job. |
| **Limits** | On the number, files, and bytes of all trees together, beside the ones per tree. |
| **One pin module** | `shelter_proto::pins`, which `src/server/ci_lock_pins.rs` and `crates/shelter-runner/src/pins.rs` use. |

The combined check also needed a lock step, extra read-only trees, and input overrides. Pins need none of them.

### Trust

The code of `nea/api#41` runs in a check of `nea/web` only because `web#12`'s author pinned it, as with any other input.

- **Secrets:** checks have none. The source is read-only, and there is no network beside loopback (observed).
- **The result:** a pin to unmerged code can make a check pass, like any input can. The warnings say when that code isn't merged anywhere.
- **Signing keys and the Nix cache:** keys stay on the host. Only trunk builds publish, so code of `nea/api` reaches the cache of `nea/web` only after a trunk commit pins it, signed by this server. That is the same as with a GitHub input.
- **Shared caches:** the cache of source bundles is keyed by the GitHub pins, and Nix verifies their hashes. Exported Shelter trees must not go into it. They live in the job's directory and are deleted with it.
- **Private projects:** these are implemented (`public`, `members`, `private`, see [project-visibility.md](project-visibility.md)). A log, a store path, or an error message of `nea/web` can show code of a private `nea/api`. So the rule is about the project and not about who looks at it:
  - A private project's tree is only exported into checks of a project that it allows as a user. Its maintainers grant that. Without the grant there is no export, and the check fails with "Pins a commit of a private project that hasn't allowed this one", without its name.
  - The visible output follows the inputs: `ci_shelter_pins::OutputAudience` (`may_see_ci_output`, `require_ci_output`) decides for a commit who sees logs, reports, build graphs, manifests, evaluated values, and closures, and who may start a VM on it. That takes read access to every project on this server that the locks pin, and a role in the project if its source-fetch credentials cover an input. `job_inputs` also records in `ci_restricted_inputs` what each job got, so a project that moves or a secret that is deleted opens nothing. Locks that can't be parsed hide the output from everyone but server admins, and the notice says what is wrong with them. **Every new way to show a job's output has to ask it.**
  - With the grant, a viewer who can't read `nea/api` sees the check status, but not the CI log or Shelter's proposal details for `nea/api` (proposal title, number, or state) on the pin card. Note that `flake.lock` itself lives in `nea/web`'s tree and remains readable to anyone who can read `nea/web`.
  - An automatic pin update writes `nea/api`'s merged commit ID and lock metadata into `nea/web`'s `flake.lock`. With the grant that is allowed. Without it, no update is written.

### What the user sees

- **Nix impact card and Linked proposals card:** one line per pinned proposal, from the table in [Recognising a pin](#recognising-a-pin), with **Update pin** where it applies.
- **Merge status:** the dependency entry says what happens next: "Merges after nea/api#41. Then the pin is updated." (or "Then update the pin." for manual projects and those that take only users' signatures).
- **Settings:** **Pin updates: manual only**, off by default.
- **REST:** `GET proposals/{n}/pins` lists them, and `POST proposals/{n}/pins/update` with `{ "input": "api" }` (supporting nested paths like `"api/core"` without URL path ambiguity) updates one, relative to `/api/v1/projects/{owner}/{name}`, beside the routes in `src/server/rest.rs`. `shl pr view` shows them. A pin that the viewer can only update with their own signature has an `update_command` instead of `can_update`.

## Decisions

Decided on 2026-12-26:

| # | Question | Decision |
| --- | --- | --- |
| 1 | Combined check or pins? | **Pins.** The required check of the commit is the only result. |
| 2 | Block merging a pin to a commit in no bookmark or tag? | **No, warn.** |
| 3 | Who updates the pin after the dependency merges? | **Shelter, automatically, with a project toggle for manual only.** A push to the dependency only offers the update. |
| 4 | Is there a setting that maps an input to a project, for inputs through a mirror such as `github:nea/api`? | **Not at first.** Add it if people run into it. |
| 5 | Does an automatic update wait for the dependency's trunk build to pass? | **No.** The dependent's own check of the update commit covers it. |

## Steps

### C1: Checks that need nixpkgs

Implemented: the first two with the move of the runner to Playpen's `playpen-nix`, the third in `src/server/ci.rs` (`Checkout::has_flake`). These were defects in the checks and not part of the feature. With the guest of the experiment (Nix 2.34.8), no check that built something from the tested nixpkgs passed:

- `nix derivation show` writes a new JSON format there. The plan of the build inputs refused it with `derivation graph is incomplete`, nothing was fetched, and the offline build failed.
- After that, the plan refused the graph with `two derivations claim the same output path`. That is normal in nixpkgs: two derivations can download the same source.
- A proposal check in a project without a `flake.nix` failed, while its trunk build passed with "no packages or checks to run".

### C2: Shelter inputs in `flake.lock`

Implemented.

- Find the Shelter pins of the lock file, export them, and give them to the runner as pinned trees. This applies to proposal checks, trunk builds, their baseline, and evaluations, on the in-process runner and on remote runners.
- Do it in one pin module in `shelter-proto` shared with `shelter-runner`.
- Name inputs with `submodules`, `lfs`, `exportIgnore`, or unknown attributes as unsupported. Refuse missing hashes and more trees than the limit.

**Done when** a flake with an input from the same server passes its check and its trunk build in the sandbox, locally and on a remote runner. Tests cover a nested input, a wrong `narHash`, a commit that doesn't exist, a deleted project, another server's URL, a private project with and without the grant, and the limits.

### P1: Recognise pins

Implemented, with tests in `src/tests/proposals_pins.rs`.

- The table in [Recognising a pin](#recognising-a-pin), on the Nix impact card, the Linked proposals card, REST, and `shl pr view`.
- Commit lookup covering unreviewed open proposals (`proposal_revisions` + commit/change ID lookup) as well as merged groups (`merged_change_ids` / `merged_head_commit_id`).
- The warnings for commits in no bookmark or tag, and for closed proposals.

**Done when** each row of that table (including unreviewed open proposals and squashed merges) is covered by a test and checked in the browser, on a phone-width screen too.

### P2: Update pins

Implemented, with tests in `src/tests/proposals_pins.rs`. `nix_flake_update_writes_the_same_file` there compares an update with the one of the real Nix; it is ignored by default, since it needs `nix` (or `SHELTER_TEST_NIX`).

- Shelter inputs in `lock_update.rs`, for `flake.lock` and the Tack lock.
- **Update pin** for an older revision (`POST proposals/{n}/pins/update` with `{ "input": "…" }`), and the automatic update after a merge, with the **Pin updates: manual only** setting.
- Updates in order for a chain.

**Done when** the commit's lock file is identical to the one that `nix flake update` writes for the same commit (the experiment showed that it can be). Tests cover a dependency rebased by its merge, a dependency squashed by its merge, a chain of three, a nested input path like `api/core`, a moved source bookmark (`409 stale_state`), a project that accepts only users' signatures, an anonymous proposal, and a private dependency without the grant.

### P3: Merging a set with pins

Implemented, with tests in `src/tests/proposals_pins.rs`.

- The planned stop, `pin_update_needed`, and the merge status text.

**Done when** tests cover a set that stops once, a chain that stops twice, a set whose members aren't inputs and that merges in one go, and a project without required checks.

C1 and C2 are useful without the rest. P1 is useful without P2.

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
