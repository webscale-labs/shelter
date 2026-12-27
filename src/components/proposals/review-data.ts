import type { ProposalLinkKind, ProposalState } from "$/enums";
import type { ProposalDetail, ProposalGroup } from "$/proposals/dto";
import type {
  DiffThread,
  DiffThreads,
  OutdatedReason,
} from "$/proposals/threads";
import type { InterdiffStatus, ProposalInterdiff } from "$/proposals/evolution";
import type { PlannedMerge, ProposalLink, ProposalLinks } from "$/proposals/links";
import type { ProposalReviewProgress } from "$/proposals/reviews";
import type { ChecksStatus, MergeGates } from "$/proposals/stack";
import { plural } from "@/lib/format";
import { rootPath } from "@/lib/project-route";

/* The revision coordinates of a diff whose lines may carry threads. */
type DiffAnchor = {
  /** The commit whose tree is the diff's new side (`from` → `to`). */
  toCommit: string | null;
  /**
   * A commit diff's old side is the merge of the commit's parents, exactly what a thread anchored
   * to that commit was positioned against. A combined diff's old side is its base tree, so an
   * old-side thread line there is another file version and never anchors inline.
   */
  oldSideSafe: boolean;
};

/**
 * Whether `thread` may be drawn at `thread.position.line` in this diff. The thread's line belongs
 * to its anchor commit's diff side, so it is only the same line when the diff shows that commit's
 * tree: for the new side, when the anchor commit is the diff's `to` commit; for the old side, only
 * in a commit diff (whose old side is that commit's parent merge). Anything else must be shown as
 * a file-level note that links to the change holding the line.
 */
export function canAnchorInline(thread: DiffThread, anchor: DiffAnchor): boolean {
  if (thread.position === null) return false;
  if (thread.position.commit_id !== anchor.toCommit) return false;
  return thread.side === "new" || anchor.oldSideSafe;
}

export function diffAnchor(toCommit: string | null, commitDiff: boolean): DiffAnchor {
  return { toCommit, oldSideSafe: commitDiff };
}

/** The combined range of the merged groups: the first merged base → the last merged tip. */
export function mergedRange(detail: ProposalDetail): { from: string; to: string } | null {
  const merged = mergedGroups(detail);
  const first = merged[0];
  const last = merged.at(-1);
  const from = first?.merged_base_commit_id ?? first?.merged_head_commit_id;
  const to = last?.merged_head_commit_id ?? last?.merged_base_commit_id;
  return from && to ? { from, to } : null;
}

/**
 * The current target bookmark → the unmerged proposal head. The server starts the diff of this range,
 * as of every other, where the head left the target's history.
 */
export function unmergedRange(detail: ProposalDetail): { from: string; to: string } | null {
  const from = detail.proposal.base_commit_id;
  const to = detail.proposal.head_commit_id;
  return from && to ? { from, to } : null;
}

/** A proposal in `state` still accepts writes: it is a draft or open. */
export function isActiveState(state: ProposalState): boolean {
  return state === "draft" || state === "open";
}

/**
 * How a page of the project at `path` names a proposal: `#N` in the project and its subprojects,
 * which share their numbers, or `owner/name#N` of another project.
 */
export function proposalRef(path: string, proposal: { path: string; number: number }): string {
  return `${rootPath(proposal.path) === rootPath(path) ? "" : proposal.path}#${proposal.number}`;
}

/** A link of a group of `linkGroups`; `own` ones belong to the proposal, not to the other end. */
type GroupedLink = { link: ProposalLink; own: boolean };

/** How many of a proposal's own links of a kind lead to projects that the viewer can't see. */
type HiddenLinkCount = { kind: ProposalLinkKind; count: number };

/** `count` proposals in projects that the viewer can't see. */
export function hiddenProposals(count: number): string {
  return count === 1 ? "A proposal in a private project" : `${count} proposals in private projects`;
}

/**
 * The links of a proposal in reading order: its dependencies, its dependents, then the related
 * proposals, each once also when both link to each other. Groups without links are left out.
 */
export function linkGroups(links: ProposalLinks): { label: string; items: GroupedLink[]; hidden: HiddenLinkCount | null }[] {
  const hidden = (kind: ProposalLinkKind) => links.hidden[kind] > 0 ? { kind, count: links.hidden[kind] } : null;
  const own = (link: ProposalLink) => ({ link, own: true });
  const theirs = (link: ProposalLink) => ({ link, own: false });
  const related = links.outgoing.filter((link) => link.kind === "related");
  return [
    { label: "Depends on", items: links.outgoing.filter((link) => link.kind === "depends_on").map(own), hidden: hidden("depends_on") },
    { label: "Needed by", items: links.incoming.filter((link) => link.kind === "depends_on").map(theirs), hidden: null },
    {
      label: "Related",
      items: [
        ...related.map(own),
        ...links.incoming
          .filter((link) => link.kind === "related"
            && !related.some((other) => other.path === link.path && other.number === link.number))
          .map(theirs),
      ],
      hidden: hidden("related"),
    },
  ].filter((group) => group.items.length > 0 || group.hidden !== null);
}

/** How each state of the checks gate reads, in a list of gates and on the Checks tab. */
export const CHECKS: Record<ChecksStatus, { label: string; caption: string }> = {
  not_required: { label: "Checks not required", caption: "This project does not require checks to merge." },
  not_configured: { label: "Checks required · no CI on this server", caption: "Checks are required, but this server runs no sandbox CI." },
  passed: { label: "Checks passed for this candidate", caption: "The current candidate has a passing check." },
  pending: { label: "Checks pending", caption: "A check of this candidate is running, or waits for a runner." },
  missing: { label: "Checks needed for this candidate", caption: "A passing check of this exact base and tip is needed before merging." },
  failed: { label: "Checks failed", caption: "The check of this candidate failed; rerun it after a fix." },
};

/** Why the server can't merge a stack whose merges are too complex to rebase. */
export const COMPLEXITY = "Too complex to rebase here: rebase it in a clone, with simpler merges, and push it";

export function conflictsLabel({ conflicts }: MergeGates): string {
  const count = conflicts.conflicted_change_ids.length;
  if (count === 0) return "No conflicts in the stack";
  return `${count} conflicted ${plural(count, "change")}${conflicts.enforced ? " (merge blocked)" : " (allowed by policy)"}`;
}

export function signaturesLabel({ signatures }: MergeGates): string {
  const count = signatures.unverified_change_ids.length;
  if (count === 0) return signatures.needs_rebase ? "Rebase and sign the changes: a merge here would drop their signatures" : "All changes have accepted signatures";
  return `${count} ${plural(count, "change")} without an accepted signature${signatures.required ? " (signatures required)" : " (signatures optional)"}`;
}

/** What a merge group lacks by itself; what an earlier group lacks is left to that group. */
function missingGates(path: string, gates: MergeGates): string[] {
  const missing = gates.dependencies.unmerged.map((dependency) => dependency.state === "closed"
    ? `Depends on ${proposalRef(path, dependency)}, which was closed without merging. Remove or replace the link.`
    : `Waiting for ${proposalRef(path, dependency)} to merge`);
  if (gates.dependencies.hidden > 0) {
    missing.push(`Waiting for ${hiddenProposals(gates.dependencies.hidden).replace(/^A /, "a ")} to merge`);
  }
  if (!gates.role.satisfied) missing.push(`You need the ${gates.role.required} role in its project`);
  if (!gates.checks.satisfied) missing.push(CHECKS[gates.checks.status].label);
  if (!gates.approvals.satisfied) missing.push(`${gates.approvals.count}/${gates.approvals.required} required approvals`);
  if (!gates.conflicts.satisfied) missing.push(conflictsLabel(gates));
  if (!gates.signatures.satisfied) missing.push(signaturesLabel(gates));
  if (!gates.complexity.satisfied) missing.push(COMPLEXITY);
  if (gates.draft) missing.push("Still a draft");
  return missing;
}

/**
 * What a planned merge of a set lacks, on a page of the project at `path`; empty when it is ready.
 * A reason that holds for only some of the proposal's groups names them.
 */
export function missingToMerge(path: string, planned: PlannedMerge): string[] {
  if (!planned.error) return [];
  if (planned.state === "closed") return ["Closed without merging"];
  const groups = new Map<string, number[]>();
  planned.gates.forEach((gates, index) => {
    for (const reason of missingGates(path, gates)) {
      groups.set(reason, [...(groups.get(reason) ?? []), planned.merged_groups + index + 1]);
    }
  });
  if (groups.size === 0) {
    const { message } = planned.error;
    return [message.charAt(0).toUpperCase() + message.slice(1)];
  }
  return [...groups].map(([reason, numbers]) => numbers.length === planned.gates.length
    ? reason : `${plural(numbers.length, "Group")} ${numbers.join(", ")}: ${reason}`);
}

/**
 * The commits a group's combined diff covers. A merged group keeps the range it landed as; an
 * unmerged group starts after the previous group's tip (or the stack base) and ends at its tip.
 */
export function groupRange(
  detail: ProposalDetail,
  group: ProposalGroup,
): { from: string; to: string } | null {
  if (group.state === "merged") {
    return group.merged_base_commit_id && group.merged_head_commit_id
      ? { from: group.merged_base_commit_id, to: group.merged_head_commit_id }
      : null;
  }
  const groups = unmergedGroups(detail);
  const index = groups.indexOf(group);
  const from = index > 0 ? groups[index - 1]?.tip_commit_id : detail.proposal.base_commit_id;
  const to = group.tip_commit_id;
  return from && to ? { from, to } : null;
}

export function commitOfChange(detail: ProposalDetail, changeId: string | undefined) {
  if (changeId === undefined) return null;
  return detail.commits.find((commit) => commit.change_id === changeId) ?? null;
}

export function groupOfChange(
  detail: ProposalDetail,
  changeId: string,
): ProposalGroup | null {
  return (
    detail.groups.find((group) => group.change_ids.includes(changeId)) ?? null
  );
}

/** The unmerged groups, oldest first, as the merge flow will take them. */
export function unmergedGroups(detail: ProposalDetail): ProposalGroup[] {
  return detail.groups.filter((group) => group.state !== "merged");
}

export function mergedGroups(detail: ProposalDetail): ProposalGroup[] {
  return detail.groups.filter((group) => group.state === "merged");
}

/** The commits of an unmerged group, oldest first. */
export function groupCommits(detail: ProposalDetail, group: ProposalGroup) {
  const groups = unmergedGroups(detail);
  const start = groups.slice(0, groups.indexOf(group)).reduce((sum, earlier) => sum + earlier.change_ids.length, 0);
  return detail.commits.slice(start, start + group.change_ids.length);
}

/** The 1-based ordinal of a group among all groups, as the proposal numbers them. */
export function groupNumber(detail: ProposalDetail, group: ProposalGroup): number {
  return group.merge_order ?? detail.groups.indexOf(group) + 1;
}

/** A short label such as `Group 2 · HTTP transport`, with the next group called out. */
export function groupLabel(detail: ProposalDetail, group: ProposalGroup): string {
  const number = groupNumber(detail, group);
  if (group.state === "merged") return `Group ${number} (merged)`;
  const unmerged = unmergedGroups(detail);
  const next = unmerged[0] === group;
  const title = group.title ? ` · ${group.title}` : "";
  const prefix = group.state === "draft" ? "Draft · " : "";
  return `${prefix}Group ${number}${title}${next ? " · Next to merge" : ""}`;
}

export function unmergedChanges(
  detail: ProposalDetail,
): { group: ProposalGroup; commitId: string; changeId: string }[] {
  const rows: { group: ProposalGroup; commitId: string; changeId: string }[] = [];
  for (const group of unmergedGroups(detail)) {
    for (const changeId of group.change_ids) {
      const commit = commitOfChange(detail, changeId);
      if (commit) rows.push({ group, changeId, commitId: commit.commit_id });
    }
  }
  return rows;
}

export function changeNeighbours(
  detail: ProposalDetail,
  changeId: string,
): { older: string | null; newer: string | null } {
  const rows = unmergedChanges(detail);
  const index = rows.findIndex((row) => row.changeId === changeId);
  return {
    older: index > 0 ? (rows[index - 1]?.changeId ?? null) : null,
    newer:
      index >= 0 && index + 1 < rows.length
        ? (rows[index + 1]?.changeId ?? null)
        : null,
  };
}


/** The reason a thread has no line, as the tab names it. */
export function outdatedLabel(
  reason: OutdatedReason | null,
  addressedIn: number | null,
): string | null {
  if (addressedIn !== null) return `Addressed in rev ${addressedIn}`;
  switch (reason) {
    case "rewritten":
      return "Line rewritten";
    case "anchor_lost":
      return "Change left the stack";
    case "too_large":
      return "File too large to map";
    default:
      return null;
  }
}

/** Threads positioned at the latest revision that a rewrite made outdated since. */
export function addressedThreads(threads: DiffThreads | null): DiffThread[] {
  return (threads?.threads ?? []).filter(
    (thread) => thread.addressed_in !== null,
  );
}

/** How many pending diff comments the review popover would submit. */
export function pendingCommentCount(threads: DiffThreads | null): number {
  return (threads?.threads ?? []).reduce(
    (count, thread) =>
      count + thread.comments.filter((comment) => comment.pending).length,
    0,
  );
}

export function progressLabel(progress: ProposalReviewProgress): string {
  return `${progress.changes_reviewed} of ${progress.change_count} reviewed`;
}

export function viewedLabel(progress: ProposalReviewProgress): string {
  return `${progress.files_viewed} viewed`;
}

export function interdiffStatusLabel(status: InterdiffStatus): string {
  switch (status) {
    case "added":
      return "new";
    case "removed":
      return "removed";
    case "unchanged":
      return "unchanged";
    case "rebase_only":
      return "rebase only";
    case "changed":
      return "rewritten";
  }
}

/** Counts and line totals of an interdiff, for its summary bar. */
export function interdiffTotals(interdiff: ProposalInterdiff) {
  let rewritten = 0;
  let rebasedOnly = 0;
  let added = 0;
  let removed = 0;
  let additions = 0;
  let deletions = 0;
  for (const change of interdiff.changes) {
    switch (change.status) {
      case "changed":
        rewritten += 1;
        break;
      case "rebase_only":
        rebasedOnly += 1;
        break;
      case "added":
        added += 1;
        break;
      case "removed":
        removed += 1;
        break;
      default:
        break;
    }
    additions += change.diff?.additions ?? 0;
    deletions += change.diff?.deletions ?? 0;
  }
  return { rewritten, rebasedOnly, added, removed, additions, deletions };
}
