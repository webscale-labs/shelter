# Linked Proposals

Status: Links, the merge gate, the card on the proposal page, the CLI flags, and merging a set are implemented, and so is checking a set together, by pinning proposed commits ([combined-checks.md](combined-checks.md)). The other steps are in [wiki-and-links-plan.md](wiki-and-links-plan.md). Linked proposals connect work that spans repositories, such as an API change and the clients that need it. They work between any two projects on one Shelter instance. A wiki edit that goes with a code change ([embedded-subprojects.md](embedded-subprojects.md)) is one use of them.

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
- A proposal has at most 50 links of its own (`links::MAX_LINKS`).
- Links are to whole proposals. A dependency counts as merged when its final merge group lands. Until then it blocks every merge group of the dependent proposal.
- The merge gates list the dependencies that still block, each with its state and the number of its groups that landed. A refused merge (`409 not_mergeable`) gives the same report, and the list filter "Ready to merge" leaves the proposal out.

References are written `owner/name#41`, or `#41` within one project and its subprojects. These share their numbers, so `nea/shelter#41` also finds a proposal of `nea/shelter+wiki`. A link always records and shows the path of the repository that has the proposal (`nea/shelter+wiki`), and the web links to its page under the parent.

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
| `DELETE proposals/{n}/links/hidden/{kind}` | Removes the links of a kind to all proposals that the caller can't see |

Adding fails with `bad_reference`, `self_link`, `link_exists`, `link_cycle`, or `too_many_links`, and removing with `link_not_found`.

## Proposal page

Links show in a card on each proposal. A set has no page or title of its own; that can come later if sets often grow past a few proposals.

A **Linked proposals** card in the sidebar lists each link with its title, project, state, and checks: first the proposals this one depends on, then the ones it is **Needed by**, then the related ones, each by project and number. A pair of proposals that both link to each other as related shows once. The author and the project's maintainers get an add field and can remove the proposal's own links while it is a draft or open. Others see no card when there are no links.

The merge gate checklist has one more entry for the dependencies. It links to each one that still blocks and says why: it is open, still a draft, partly merged, or closed without merging. A closed one needs its link removed or replaced.

### Private projects

A viewer who can't read a linked project ([project-visibility.md](project-visibility.md)) learns nothing about it but that a link exists:

- The card, the merge gate, and `shl pr view` say "a proposal in a private project", or how many there are, without a name, number, title, or state. REST counts them in `hidden`.
- An incoming link from such a project isn't shown at all, since it matters only there.
- A dependency in one still blocks the merge. **Merge with dependencies** shows the plan without it and what only it needs, and isn't ready.
- Whoever may edit the proposal can remove these links without knowing where they lead, all of one kind at once.
- Adding or removing a link by name answers `project_not_found`.
- A link event on the timeline keeps its kind only. That also holds for a project that has moved since, as the event has its old path.

## Merging a set

**Merge with dependencies** lands a proposal and its unmerged dependencies, dependencies first. The button is in the merge status card of an open proposal while a dependency hasn't merged. The user must be allowed to merge every proposal of the set.

1. The dialog plans every merge as a dry run and lists the proposals in merge order, each with what it still lacks. If one isn't ready, nothing can merge.
2. The user confirms the plan. Shelter plans again, and refuses with `409 stale_state` if the proposals, their order, or a head commit changed. It compares the proposals before it evaluates any of them. The dialog then shows the new plan and asks again.
3. Shelter merges one by one, with all remaining groups of each proposal and the `rebase` strategy. Linked issues close, and source bookmarks stay. Each merge names the head commit that the dialog showed, so a push in between stops the set. Shelter also checks the user again before each merge: a ban, or a role or admin right that is gone, stops the set.
4. It stops at the first failure. Proposals that already merged stay merged, and the rest stay open. The dialog shows which ones merged, which one failed and why, and which ones were not tried. After a complete merge it closes and announces the result, and the focus moves to the heading of the merge status card.

What the plan covers:

- The set is the proposal and everything it depends on, directly or through others, without what has merged. Each proposal is in it once. Independent ones go by project and number, so the order is always the same. `related` links don't matter. A set of more than 50 proposals (`links::MAX_SET`) is refused with `422 set_too_large`.
- A dependency counts as merged when it comes earlier in the plan. Every other gate is evaluated as it is now.
- A closed dependency can't merge, so the set isn't ready until its link is removed or replaced.
- When two proposals of the set target the same bookmark, the earlier one moves it. The later one isn't ready if that is certain to stop it, and its reason names the earlier one and what to do:
  - The project requires checks. A check covers the proposal on the target of its time, so the later one needs a new check, even if it is stacked on the earlier one. Merge the earlier one by itself, check the later one again, then merge the rest.
  - The project accepts only the signatures of users (**User keys only**), and the merge would rewrite the later one's changes. Rebase it onto the earlier one and push it again: a proposal stacked on the one before it lands without a rewrite.
- The plan can't see other effects of an earlier merge, so the later proposal can still conflict.
- A proposal stacked on an earlier one has the changes of that one too. They landed with it, also when it was squashed, so the later proposal then has only its own ([proposals.md](proposals.md#merge--auto-rebase-execution-write-path)).
- A proposal whose source bookmark is the target of an earlier one changes when that one lands. The set then stops there, and the user confirms the rest again.

If someone else merges a proposal of the set while it runs, that proposal counts as merged when it landed at the head commit that the dialog showed, and the set goes on. If it landed at another one, the set stops.

This is not atomic. Each repository has its own operation log, and Shelter doesn't promise all-or-nothing across them. The dialog says so.

Once its first merge starts, the set finishes even if the client disconnects or its request times out. Only a stop of the server cuts it short. Each merge recovers from that by itself, so the set needs no recovery of its own: the user runs it again for the rest.

The REST calls are relative to `/api/v1/projects/{owner}/{name}`. The RPCs `plan_merge_set` and `merge_set` do the same.

| Call | Effect |
| --- | --- |
| `POST proposals/{n}/merge-set?dry_run=true` | Answers the plan: `proposals` in merge order, and `ready` |
| `POST proposals/{n}/merge-set` with `{ "proposals": [{ "path": "nea/api", "number": 41, "head_commit_id": "…" }, …] }` | Merges the set, which must be the whole plan in its order |

Each proposal of a plan has its `path`, `number`, `title`, `state`, `to_bookmark`, `head_commit_id`, `merged_groups`, the `gates` of its unmerged groups, `pin_update_after` (why the set will stop before it, or `null`), and an `error` with the `code` and `message` of why it can't merge, or `null`.

The merge answers `200` with `merged`, `failed` (the proposal and its `error`, or `null`), and `not_tried` once at least one proposal has merged. A `409` means that nothing merged: `stale_state`, `not_mergeable` with the plan's proposals in `details.proposals`, or the error of the first merge, such as `merge_conflict`. For a proposal that an earlier one spoils, `error` is `not_mergeable` (its check) or `signature_required`, and its `gates` still show it as mergeable, since by itself it is.

## Checking a set together

This is what makes linked proposals more than cross-references. When `nea/web` takes `nea/api` as a flake input, `web#12` pins the proposed commit of `nea/api#41` in its own `flake.lock`, and its ordinary check tests that.

[combined-checks.md](combined-checks.md) has the design and the experiment behind it. The main points:

- **Input mapping:** a flake input names a Shelter project by its Git URL, `git+https://…/nea/api.git`.
- **Fetching:** the server exports locked Shelter inputs from its storage and gives them to the sandbox as pinned trees. The sandbox still has no access to Shelter.
- **One result:** the required check of the commit as it is. An earlier design with a separate combined check was dropped, because a combined pass let a broken trunk through in the experiment.
- **Pins to unmerged work:** Shelter shows which proposal a pin names, and warns while the commit is in no bookmark or tag.
- **After the merge:** Shelter finds the merged commit by its jj change ID and updates the pin, unless the project wants that manual. **Merge with dependencies** stops there, once per level of a chain.

## Order of work

1. Links, references, and the card
2. The `depends_on` merge gate
3. **Merge with dependencies**
4. Pins across the set, including pin updates ([combined-checks.md](combined-checks.md#steps))

Links between Shelter instances are out of scope.

## Open questions

1. Should issues link across projects the same way, so that one issue closes when proposals in several projects land?
2. Can a dependency name one merge group instead of the whole proposal?
