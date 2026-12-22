# Linked Proposals

Status: Links, the merge gate, the card on the proposal page, and the CLI flags are implemented. Merging a set is design, and checking a set together is still an experiment. The steps to build it are in [wiki-and-links-plan.md](wiki-and-links-plan.md). Linked proposals connect work that spans repositories, such as an API change and the clients that need it. They work between any two projects on one Shelter instance. A wiki edit that goes with a code change ([embedded-subprojects.md](embedded-subprojects.md)) is one use of them.

## Links

| Kind | Meaning | Effect on merging |
| --- | --- | --- |
| `depends_on` | This proposal needs the other one to land first | Blocks this proposal until the other has merged |
| `related` | For context only | None |

- `proposal_links`: `from_proposal_id`, `to_proposal_id`, `kind`, `created_by_id`, `created_at`. The primary key is the pair, so there is at most one link from one proposal to another. To change its kind, remove it and add it again.
- A `depends_on` link that would close a cycle is refused. Projects that need each other's change at the same time must split one of the proposals, for example by adding the new API before removing the old one.
- The author of the `from` proposal and that project's maintainers can add and remove its links. The other project needs to do nothing, because a link never blocks the proposal it points to.
- If a dependency closes without merging, the dependent proposal stays blocked and says why. Its author removes the link or points it at a replacement.
- A merged or closed proposal keeps its links as they are. Others can still link to it.
- Deleting a project removes the links of its proposals, in both directions.
- Links are to whole proposals. A dependency counts as merged when its final merge group lands. Until then it blocks every merge group of the dependent proposal.
- The merge gates list the dependencies that still block, each with its state and the number of its groups that landed. A refused merge (`409 not_mergeable`) gives the same report, and the list filter "Ready to merge" leaves the proposal out.

References are written `owner/name#41`, or `#41` within one project and its subprojects.

```sh
shl pr --depends-on nea/api#41
shl pr --related nea/docs#12
shl pr --depends-on '#41'
```

`#41` needs quotes, since a shell reads a word that starts with `#` as a comment. Both flags can be repeated and work when a proposal is opened or updated. A failed link doesn't undo the proposal: the others are still added, and the command names the failures and fails. `shl pr view` lists the links ([cli.md](../docs/cli.md#proposals)).

The REST calls are relative to `/api/v1/projects/{owner}/{name}`. Each answers with the proposal's `outgoing` links and the `incoming` ones of other proposals, dependencies first. A link has the other proposal's project, number, title, state, and the status of the check of its latest head. The RPCs `proposal_links`, `add_proposal_link`, and `remove_proposal_link` do the same.

| Call | Effect |
| --- | --- |
| `GET proposals/{n}/links` | Lists the links |
| `POST proposals/{n}/links` with `{ "to": "nea/api#41", "kind": "depends_on" }` | Adds a link |
| `DELETE proposals/{n}/links/{owner}/{name}/{m}` | Removes the link to `owner/name#m` |

Adding fails with `bad_reference`, `self_link`, `link_exists`, or `link_cycle`, and removing with `link_not_found`.

## Proposal page

Links show in a card on each proposal. A set has no page or title of its own; that can come later if sets often grow past a few proposals.

A **Linked proposals** card in the sidebar lists each link with its title, project, state, and checks: first the proposals this one depends on, then the ones it is **Needed by**, then the related ones, each by project and number. A pair of proposals that both link to each other as related shows once. The author and the project's maintainers get an add field and can remove the proposal's own links while it is a draft or open. Others see no card when there are no links.

The merge gate checklist has one more entry for the dependencies. It links to each one that still blocks and says why: it is open, still a draft, partly merged, or closed without merging. A closed one needs its link removed or replaced.

If Shelter gains private projects, a viewer who can't see a linked project gets only "a proposal in a private project", without its name or title.

## Merging a set

**Merge with dependencies** lands a proposal and its unmerged dependencies, dependencies first. The user must be allowed to merge every one of them.

1. Plan every merge as a dry run. If any proposal isn't ready, nothing merges, and the dialog lists what is missing.
2. Merge one by one. Each merge names the head commit that the dialog showed, so a push in between stops the set.
3. Stop at the first failure. Proposals that already merged stay merged, and the rest stay open.

This is not atomic. Each repository has its own operation log, and Shelter doesn't promise all-or-nothing across them. The dialog says so, and shows which proposals landed after a partial result. Each merge already recovers from a crash by itself, so an interrupted set needs no recovery of its own: the user runs it again for the rest.

## Checking a set together

This is what would make linked proposals more than cross-references. When `nea/web` takes `nea/api` as a flake input, its checks could run against the proposed `nea/api` instead of the locked one:

```sh
nix flake check --override-input api <head of nea/api#41>
```

Open points:

- **Input mapping:** matching a flake input to a Shelter project by its URL, with an explicit mapping where that fails.
- **Fetching:** the sandbox fetches only public GitHub inputs from `flake.lock` ([proposals.md](proposals.md)). It would need the linked project's tree from Shelter itself.
- **Result identity:** a result belongs to the exact commits of the whole set. A push to a dependency makes the dependents' results stale.
- **After the merge:** `flake.lock` still names the old `nea/api`. The dependent proposal needs a lock update to the merged commit, and a check of that, before it merges. This conflicts with merging a set in one step.

## Order of work

1. Links, references, and the card
2. The `depends_on` merge gate
3. **Merge with dependencies**
4. Checks across the set, including lock updates

Links between Shelter instances are out of scope.

## Open questions

1. Should issues link across projects the same way, so that one issue closes when proposals in several projects land?
2. Can a dependency name one merge group instead of the whole proposal?
