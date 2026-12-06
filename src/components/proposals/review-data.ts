import type { DiffFileData } from "@/components/ui/diff-view";
import { toConflictFile } from "@/lib/conflicts";
import type { DiffFile } from "$/reads";
import type { ProposalDetail, ProposalGroup } from "$/proposals/dto";
import type {
  DiffThread,
  DiffThreads,
  OutdatedReason,
} from "$/proposals/threads";
import type { InterdiffStatus, ProposalInterdiff } from "$/proposals/evolution";
import type { ProposalReviewProgress } from "$/proposals/reviews";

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

/** The anchor of a diff rendered at `toCommit`. */
export function diffAnchor(toCommit: string | null, commitDiff: boolean): DiffAnchor {
  return { toCommit, oldSideSafe: commitDiff };
}

/** A changed file for `DiffView`, from the reads API's file. */
export function toDiffFile(file: DiffFile, changeId?: string): DiffFileData {
  return {
    path: file.path,
    status: file.binary ? "binary" : file.change,
    patch: file.patch ?? undefined,
    meta:
      file.patchTooLarge || file.tooLarge
        ? "Too large to show"
        : file.conflicted
          ? "Conflicted"
          : undefined,
    changeId,
    conflict: file.conflict ? toConflictFile(file.conflict) : undefined,
  };
}

/** A short form of a change or commit ID for dense rows: its first 8 characters. */
export function shortId(id: string | null | undefined): string {
  if (!id) return "";
  return id.length > 8 ? `${id.slice(0, 8)}…` : id;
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

/** The current target bookmark tree → the unmerged proposal head. */
export function unmergedRange(detail: ProposalDetail): { from: string; to: string } | null {
  const from = detail.proposal.base_commit_id;
  const to = detail.proposal.head_commit_id;
  return from && to ? { from, to } : null;
}

/** The proposal still accepts writes: it is a draft or open. */
export function isActiveProposal(detail: ProposalDetail): boolean {
  return detail.proposal.state === "draft" || detail.proposal.state === "open";
}

/**
 * The trees a group's combined diff covers. A merged group keeps the range it landed as; an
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

/** The commit of `changeId` in the current stack, when it is there. */
export function commitOfChange(detail: ProposalDetail, changeId: string | undefined) {
  if (changeId === undefined) return null;
  return detail.commits.find((commit) => commit.change_id === changeId) ?? null;
}

/** The group holding `changeId`, when one does. */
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

/** The unmerged changes of all groups, oldest first. */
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

/** The changes before and after `changeId` among the unmerged changes. */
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

/** Progress as `2 of 4 reviewed` / `3 viewed`. */
export function progressLabel(progress: ProposalReviewProgress): string {
  return `${progress.changes_reviewed} of ${progress.change_count} reviewed`;
}

export function viewedLabel(progress: ProposalReviewProgress): string {
  return `${progress.files_viewed} viewed`;
}

/** The review states as compact badges. */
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

/** A short, human relative time for ISO timestamps. */
export function timeAgo(iso: string | null | undefined): string {
  if (!iso) return "";
  const then = new Date(iso).getTime();
  if (!Number.isFinite(then)) return "";
  const seconds = Math.max(0, Math.round((Date.now() - then) / 1000));
  if (seconds < 60) return "just now";
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return `${minutes} min ago`;
  const hours = Math.round(minutes / 60);
  if (hours < 24) return `${hours} ${hours === 1 ? "hour" : "hours"} ago`;
  const days = Math.round(hours / 24);
  if (days < 31) return `${days} ${days === 1 ? "day" : "days"} ago`;
  const months = Math.round(days / 30);
  if (months < 12) return `${months} ${months === 1 ? "month" : "months"} ago`;
  const years = Math.round(months / 12);
  return `${years} ${years === 1 ? "year" : "years"} ago`;
}
