import { compareRevisions, revisionDiff, type DiffView as Diff } from "$/reads";
import type { ProposalDetail, ProposalGroup } from "$/proposals/dto";
import type {
  EvolutionRevision,
  InterdiffChange,
  ProposalEvolution as Evolution,
} from "$/proposals/evolution";
import type { ProposalInterdiff } from "$/proposals/evolution";
import { proposalRangeThreads, proposalThreads } from "$/proposals/threads";
import type { DiffThread, DiffThreads } from "$/proposals/threads";
import type { ProposalReviewProgress } from "$/proposals/reviews";
import { proposalEvolution, proposalInterdiff } from "$/proposals/rpc";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { toDiffFile } from "@/lib/diff-files";
import { commitRev, projectHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

import { ProposalReview } from "./conversation-controls";
import {
  AddressedThreads,
  ChangeKeyboard,
  FileTreePanel,
  InterdiffControls,
  MarkReviewedButton,
  ReviewDiff,
} from "./review-mutations";
import {
  addressedThreads,
  changeNeighbours,
  commitOfChange,
  diffAnchor,
  groupLabel,
  groupOfChange,
  groupRange,
  interdiffStatusLabel,
  interdiffTotals,
  isActiveProposal,
  mergedGroups,
  mergedRange,
  pendingCommentCount,
  progressLabel,
  shortId,
  timeAgo,
  unmergedChanges,
  unmergedGroups,
  unmergedRange,
  viewedLabel,
} from "./review-data";

type ProposalTabProps = {
  path: string;
  detail: ProposalDetail;
  searchParams: { get(name: string): string | null };
  progress: ProposalReviewProgress;
};

function Problem({ error }: { error: unknown }) {
  return (
    <Empty className="border border-dashed border-border bg-card">
      <EmptyHeader>
        <EmptyTitle>Nothing to show here</EmptyTitle>
        <EmptyDescription>{error instanceof Error ? error.message : String(error)}</EmptyDescription>
      </EmptyHeader>
    </Empty>
  );
}

/** The threads of the proposal, or why they could not be read: the tab shows the failure. */
function loadThreads(path: string, number: number, revision: number | null = null): Promise<DiffThreads | Error> {
  return proposalThreads(path, number, revision).catch((error: unknown) =>
    error instanceof Error ? error : new Error(String(error)),
  );
}

/**
 * The threads of the files `diff` shows. A thread anchored to the diff's own new side is drawn
 * inline; in a combined diff the lines of other commits in the range are another version of the
 * file, so those threads stay file-level notes that link to the change holding the line. A commit
 * diff shows only its own commit's threads.
 */
function threadsFor(
  threads: DiffThreads,
  diff: Diff,
  toCommit: string | null,
  commitDiff: boolean,
): DiffThread[] {
  const paths = new Set(diff.files.map((file) => file.path));
  const anchor = diffAnchor(toCommit, commitDiff);
  return threads.threads.filter(
    (thread) =>
      paths.has(thread.file_path) &&
      (thread.position?.commit_id === anchor.toCommit || !commitDiff),
  );
}

/** Only lines in the patch can host an annotation; others stay at the top of their file. */
function displayedThreadLines(
  files: Diff["files"],
  threads: readonly DiffThread[],
  lines: ReadonlyMap<string, number>,
) {
  const patches = new Map(files.map((file) => [file.path, file.conflicted ? null : file.patch]));
  const hunks = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/gm;
  return Object.fromEntries(threads.flatMap((thread) => {
    const line = lines.get(thread.id);
    const patch = patches.get(thread.file_path);
    if (line === undefined || !patch) return [];
    for (const hunk of patch.matchAll(hunks)) {
      const old = thread.side === "old";
      const start = Number(hunk[old ? 1 : 3]);
      const count = Number(hunk[old ? 2 : 4] ?? 1);
      if (line >= start && line < start + count) return [[thread.id, line]];
    }
    return [];
  }));
}

async function loadRangeThreads(path: string, number: number, range: { from: string; to: string }) {
  try {
    return await proposalRangeThreads(path, number, range.from, range.to);
  } catch (error) {
    return error instanceof Error ? error : new Error(String(error));
  }
}


function LayoutSwitch({
  href,
  layout,
}: {
  href: { stacked: string; split: string };
  layout: "stacked" | "split";
}) {
  return (
    <div className="flex items-center gap-0.5 rounded-md bg-secondary p-0.5">
      <a
        href={href.stacked}
        aria-current={layout === "stacked" ? "page" : undefined}
        className={cn(
          "rounded-sm px-3 py-1 text-caption",
          layout === "stacked" ? "border border-border bg-background text-foreground" : "text-muted-foreground hover:text-foreground",
        )}
      >
        Unified
      </a>
      <a
        href={href.split}
        aria-current={layout === "split" ? "page" : undefined}
        className={cn(
          "rounded-sm px-3 py-1 text-caption",
          layout === "split" ? "border border-border bg-background text-foreground" : "text-muted-foreground hover:text-foreground",
        )}
      >
        Split
      </a>
    </div>
  );
}

function ScopePills({
  path,
  number,
  detail,
  scope,
  tab,
}: {
  path: string;
  number: number;
  detail: ProposalDetail;
  scope: string;
  tab: "files" | "changes";
}) {
  const groups = detail.groups;
  if (groups.length <= 1 && mergedGroups(detail).length === 0) return null;
  const href = (value: string) =>
    `${projectHref(path, `/proposals/[number]/${tab}`, { number })}${value === "all" ? "" : `?group=${encodeURIComponent(value)}`}`;
  const unmergedCount = unmergedChanges(detail).length;
  const mergedOnly = mergedGroups(detail).length > 0 && unmergedCount === 0;
  return (
    <div className="flex flex-wrap items-center gap-2">
      <span className="text-caption text-muted-foreground">Scope:</span>
      {[{
        value: "all",
        label: mergedOnly
          ? `All merged · ${groups.reduce((count, group) => count + group.change_ids.length, 0)} changes`
          : `All unmerged · ${unmergedCount} changes`,
      }].map((pill) => (
        <a
          key={pill.value}
          href={href(pill.value)}
          aria-current={scope === "all" ? "page" : undefined}
          className={cn(
            "rounded-md border px-3 py-1.5 text-caption",
            scope === "all"
              ? "border-accent bg-secondary text-foreground"
              : "border-border bg-card text-muted-foreground hover:text-foreground",
          )}
        >
          {pill.label}
        </a>
      ))}
      {groups.map((group) => (
        <a
          key={group.id}
          href={href(group.id)}
          aria-current={scope === group.id ? "page" : undefined}
          className={cn(
            "rounded-md border px-3 py-1.5 text-caption",
            scope === group.id
              ? "border-accent bg-secondary text-foreground"
              : "border-border bg-card text-muted-foreground hover:text-foreground",
          )}
        >
          {group.state === "merged" ? "✓ " : ""}
          {groupLabel(detail, group).replace(" · Next to merge", "")} ({group.change_ids.length})
        </a>
      ))}
    </div>
  );
}

/** The group scope of a tab's URL: `all`, or the id of one of the proposal's groups. */
function scopeOf(detail: ProposalDetail, value: string | null): ProposalGroup | null {
  if (value === null || value === "all") return null;
  const id = value.startsWith("group:") ? value.slice("group:".length) : value;
  return detail.groups.find((group) => group.id === id) ?? null;
}

/**
 * The anchor a combined diff's new-side comments are created against: the range's head commit.
 * The server blames each line back to the change that last touched it, so this is only the
 * commit the diff is shown at, never a claim that the head owns the file.
 */
function headAnchor(detail: ProposalDetail, toCommit: string | null) {
  if (toCommit === null) return undefined;
  const commit = detail.commits.find((row) => row.commit_id === toCommit);
  return commit ? { changeId: commit.change_id, commitId: toCommit } : undefined;
}

function diffStats(diff: Diff) {
  return (
    <span className="flex items-center gap-1.5 font-mono text-caption tabular-nums">
      <span className="text-syntax-string">+{diff.additions.toLocaleString()}</span>
      <span className="text-syntax-constant">−{diff.deletions.toLocaleString()}</span>
    </span>
  );
}

/**
 * The Files tab: the combined diff of the unmerged stack (or of one merge group), the file tree
 * with `Viewed` marks, and the proposal's diff threads anchored to their lines where the diff
 * shows the thread's own commit.
 */
export async function ProposalFiles({ path, detail, searchParams, progress }: ProposalTabProps) {
  const number = detail.proposal.number;
  const scope = scopeOf(detail, searchParams.get("group") ?? searchParams.get("scope"));
  const layout = searchParams.get("layout") === "split" ? "split" : "stacked";
  const focus = searchParams.get("file");

  const merged = mergedGroups(detail);
  const unmerged = unmergedGroups(detail);
  const mergedOnly = merged.length > 0 && unmerged.length === 0;
  const range = scope
    ? groupRange(detail, scope)
    : mergedOnly
      ? mergedRange(detail)
      : unmergedRange(detail);
  if (!range) return <Problem error="The proposal's stack could not be read." />;
  const threadsPromise = loadRangeThreads(path, number, range);

  let diff: Diff;
  try {
    // The same exact commit IDs are used for the diff and the thread coordinates.
    diff = await compareRevisions(path, commitRev(range.from), commitRev(range.to));
  } catch (error) {
    return <Problem error={error} />;
  }

  const threadResult = await threadsPromise;
  const threadList = threadResult instanceof Error ? null : threadResult.data;
  const changesInScope = new Set((scope ? [scope] : mergedOnly ? merged : unmerged).flatMap((group) => group.change_ids));
  const threads = threadList ? threadsFor(threadList, diff, range.to, false).filter((thread) => changesInScope.has(thread.change_id)) : [];
  const inlineLines = threadResult instanceof Error ? {}
    : displayedThreadLines(diff.files, threads, new Map(threadResult.lines.map((line) => [line.thread_id, line.line])));
  const toCommit = range.to;
  const files = diff.files.map((file) => toDiffFile(file));
  // Only the unmerged combined diff of an active proposal is the stack the Viewed marks belong
  // to: groups (merged or not), merged ranges, and closed proposals show the diff read-only.
  const reviewable = isActiveProposal(detail) && !mergedOnly && (scope === null || scope.state !== "merged");
  const viewedEditable = reviewable && scope === null;
  const viewed = viewedEditable ? progress.viewed_files : undefined;
  const unresolved = Object.fromEntries(diff.files.map(({ path }) => [path, 0]));
  for (const thread of threads) if (!thread.resolved) unresolved[thread.file_path]++;

  const hrefFor = (nextLayout: "stacked" | "split") => {
    const search = new URLSearchParams();
    if (scope) search.set("group", scope.id);
    if (focus) search.set("file", focus);
    if (nextLayout === "split") search.set("layout", "split");
    const query = search.toString();
    return `${projectHref(path, "/proposals/[number]/files", { number })}${query ? `?${query}` : ""}`;
  };

  const next = unmerged[0];
  const reviewGroup = scope ?? next;
  const changeCount = scope ? scope.change_ids.length : mergedOnly ? merged.reduce((count, group) => count + group.change_ids.length, 0) : unmergedChanges(detail).length;

  return (
    <div className="flex min-w-0 flex-col gap-4">
      <ScopePills path={path} number={number} detail={detail} scope={scope ? scope.id : "all"} tab="files" />
      <div className="flex flex-wrap items-center gap-3">
        <div className="min-w-0 flex-1">
          <h2 className="text-label font-bold text-foreground">
            {scope
              ? groupLabel(detail, scope)
              : mergedOnly
                ? "All merged groups combined"
                : merged.length > 0
                  ? "All unmerged changes combined"
                  : "All changes combined"}
          </h2>
          <p className="flex flex-wrap items-center gap-x-1.5 text-caption text-muted-foreground">
            <span>
              {mergedOnly
                ? `What landed in ${detail.proposal.to_bookmark} · ${changeCount} changes · ${shortId(range.from)} → ${shortId(range.to)}`
                : `${changeCount} changes · ${shortId(range.from)} → ${shortId(range.to)}`}
            </span>
            <span aria-hidden>·</span>
            {diffStats(diff)}
          </p>
        </div>
        <LayoutSwitch layout={layout} href={{ stacked: hrefFor("stacked"), split: hrefFor("split") }} />
        {reviewGroup && reviewable && (
          <ProposalReview
            path={path}
            detail={detail}
            progress={progress}
            groupId={reviewGroup.id}
            pendingCount={pendingCommentCount(threadList)}
          />
        )}
      </div>

      <div className="flex min-w-0 flex-col items-start gap-4 lg:flex-row">
        <FileTreePanel
          files={diff.files.map((file) => ({
            path: file.path,
            additions: file.additions,
            deletions: file.deletions,
          }))}
          viewed={viewed ?? []}
          unresolved={unresolved}
          focus={focus}
          title={`${diff.files.length} ${diff.files.length === 1 ? "file" : "files"}`}
          summary={viewedEditable ? viewedLabel(progress) : undefined}
        />
        <div className="flex min-w-0 flex-1 flex-col gap-3">
          {threadResult instanceof Error && (
            <Card size="sm" className="border-warning/60 px-3.5 py-2.5">
              <p className="text-label font-bold">Comments could not be loaded</p>
              <p className="text-caption text-muted-foreground">{threadResult.message}</p>
            </Card>
          )}
          {diff.files.length === 0 ? (
            <Empty className="border border-dashed border-border bg-card">
              <EmptyHeader>
                <EmptyTitle>No changes</EmptyTitle>
                <EmptyDescription>This scope changes no files against its base.</EmptyDescription>
              </EmptyHeader>
            </Empty>
          ) : (
            <ReviewDiff
              key={`${range.from}:${range.to}`}
              path={path}
              number={number}
              files={files}
              threads={threads}
              inlineLines={inlineLines}
              threadAnchor={headAnchor(detail, toCommit)}
              toCommit={toCommit}
              commitDiff={false}
              viewed={viewed}
              viewedEditable={viewedEditable}
              layout={layout}
              commentable={reviewable}
            />
          )}
          {threadList !== null && (
            <p className="text-caption text-muted-foreground">
              {threads.filter((thread) => !thread.resolved).length} unresolved threads in this scope.
              {reviewable && " Select a line on the new side to comment. To comment on a removed line, open its individual change."}
            </p>
          )}
        </div>
      </div>
    </div>
  );
}

function ChangeRow({
  path,
  number,
  detail,
  group,
  changeId,
  selected,
  reviewed,
}: {
  path: string;
  number: number;
  detail: ProposalDetail;
  group: ProposalGroup;
  changeId: string;
  selected: boolean;
  reviewed: boolean;
}) {
  const commit = commitOfChange(detail, changeId);
  if (!commit) return null;
  const href = `${projectHref(path, "/proposals/[number]/changes", { number })}?change=${changeId}`;
  return (
    <li>
      <a
        href={href}
        aria-current={selected ? "page" : undefined}
        className={cn(
          "flex flex-col gap-1 border-t border-border px-3.5 py-2.5 hover:bg-secondary",
          selected && "bg-secondary",
        )}
      >
        <span className="flex items-center gap-2">
          <span aria-hidden className={cn("size-1.5 rounded-full", reviewed ? "bg-success" : "bg-border")} />
          <span className="font-mono text-caption text-foreground">{shortId(changeId)}</span>
          {reviewed ? (
            <Badge tone="success" size="sm">
              ✓ reviewed
            </Badge>
          ) : (
            <Badge tone="outline" size="sm">
              in {group.state === "merged" ? "merged group" : "stack"}
            </Badge>
          )}
        </span>
        <span className="text-caption text-foreground">{commit.description}</span>
        <span className="flex items-center gap-2 text-caption text-muted-foreground">
          <span className="font-mono">{shortId(commit.commit_id)}</span>
          {commit.verified_signer
            ? <span className="text-success">✓ signed by {commit.verified_signer}</span>
            : commit.signed && <span className="text-warning">unverified signature</span>}
          {commit.conflicted && <span className="text-destructive">conflicted</span>}
        </span>
      </a>
    </li>
  );
}

/**
 * The Changes tab: the group/changes rail, the selected change (`?change=`) with its diff as one
 * commit (`this`), as the stack up to it (`upto`), or as its whole group (`group`), and the
 * change's review mark.
 */
export async function ProposalChanges({ path, detail, searchParams, progress }: ProposalTabProps) {
  const number = detail.proposal.number;
  const groups = unmergedGroups(detail);
  const changes = unmergedChanges(detail);
  const requested = searchParams.get("change");
  const selectedId =
    (requested && changes.some((row) => row.changeId === requested) ? requested : null) ??
    changes.at(-1)?.changeId ??
    null;
  const selectedCommit = selectedId ? commitOfChange(detail, selectedId) : null;
  const selectedGroup = selectedId ? groupOfChange(detail, selectedId) : null;
  const scopeParam = searchParams.get("scope");
  const scope = scopeParam === "upto" ? "upto" : scopeParam === "group" ? "group" : "this";

  let diff: Diff | null = null;
  let diffError: unknown = null;
  const commitDiff = scope === "this";
  let range: { from: string; to: string } | null = null;
  if (selectedCommit) {
    try {
      if (scope === "this") {
        diff = await revisionDiff(path, commitRev(selectedCommit.commit_id));
      } else if (scope === "group" && selectedGroup) {
        range = groupRange(detail, selectedGroup);
        if (range === null) throw new Error("This group's stack could not be read.");
        diff = await compareRevisions(path, commitRev(range.from), commitRev(range.to));
      } else {
        // The stack up to and including the selected change: proposal base → the change's commit.
        const from = detail.proposal.base_commit_id;
        if (!from) throw new Error("The proposal's base could not be read.");
        range = { from, to: selectedCommit.commit_id };
        diff = await compareRevisions(path, commitRev(from), commitRev(range.to));
      }
    } catch (error) {
      diffError = error;
    }
  }

  const toCommit = diff?.commit.commitId ?? null;
  const message = diff && toCommit === selectedCommit?.commit_id ? diff.commit.description : "";
  const firstBreak = message.indexOf("\n");
  const description = firstBreak === -1 ? "" : message.slice(firstBreak + 1).trim();
  // Only a single-commit diff has files that belong to one change; a combined diff's files span
  // several changes, so no file is labelled with the selected (or head) change.
  const ownerChange = commitDiff ? selectedCommit?.change_id : undefined;
  const files = diff ? diff.files.map((file) => toDiffFile(file, ownerChange)) : [];
  const threadResult = range && diff ? await loadRangeThreads(path, number, range) : await loadThreads(path, number);
  const threads = threadResult instanceof Error ? threadResult : "data" in threadResult ? threadResult.data : threadResult;
  const threadList = threads instanceof Error ? null : threads;
  const selectedIndex = changes.findIndex((change) => change.changeId === selectedId);
  const scopedChanges = new Set(scope === "group" ? selectedGroup?.change_ids : changes.slice(0, selectedIndex + 1).map((change) => change.changeId));
  const threadsInDiff = diff && threadList ? threadsFor(threadList, diff, toCommit, commitDiff)
    .filter((thread) => commitDiff || scopedChanges.has(thread.change_id)) : [];
  const inlineLines = diff && "lines" in threadResult
    ? displayedThreadLines(diff.files, threadsInDiff, new Map(threadResult.lines.map((line) => [line.thread_id, line.line])))
    : undefined;
  const reviewed = new Set(progress.reviewed_changes);
  const active = isActiveProposal(detail);

  const neighbours = selectedId ? changeNeighbours(detail, selectedId) : { older: null, newer: null };
  const href = (changeId: string, nextScope = scope) =>
    `${projectHref(path, "/proposals/[number]/changes", { number })}?change=${changeId}&scope=${nextScope}`;
  const scopeHref = (nextScope: "this" | "upto" | "group") => href(selectedId ?? "", nextScope);
  const merged = mergedGroups(detail);

  return (
    <div className="flex min-w-0 flex-col gap-4">
      <div className="flex flex-wrap items-center gap-3">
        <div className="min-w-0 flex-1">
          <h2 className="text-label font-bold text-foreground">
            {groups.length} {groups.length === 1 ? "group" : "groups"} · oldest first
          </h2>
          <p className="text-caption text-muted-foreground">{progressLabel(progress)}</p>
        </div>
        {unmergedGroups(detail)[0] && active && (
          <ProposalReview
            path={path}
            detail={detail}
            progress={progress}
            groupId={unmergedGroups(detail)[0]?.id}
            pendingCount={pendingCommentCount(threadList)}
          />
        )}
      </div>

      <ChangeKeyboard older={neighbours.older ? href(neighbours.older) : null} newer={neighbours.newer ? href(neighbours.newer) : null}>
        <Card size="sm" className="w-full gap-0 p-0 lg:w-[300px] lg:shrink-0">
          <div className="flex items-center gap-2 px-3.5 py-2.5">
            <span className="text-label font-bold">{groups.length} groups</span>
            <span className="ms-auto text-caption text-muted-foreground">{progressLabel(progress)}</span>
          </div>
          <div className="border-t border-border px-3.5 py-2.5 text-caption text-muted-foreground">
            All unmerged changes ({changes.length})
          </div>
          <div className="border-t border-border px-3.5 py-2.5 font-mono text-caption text-muted-foreground">
            {detail.proposal.to_bookmark} · base {shortId(detail.proposal.base_commit_id)}
          </div>
          <ul className="flex flex-col">
            {merged.map((group) => (
              <li key={group.id} className="border-t border-border bg-card-muted px-3.5 py-2.5">
                <a
                  href={`${projectHref(path, "/proposals/[number]/files", { number })}?group=${encodeURIComponent(group.id)}`}
                  className="flex flex-col gap-0.5"
                >
                  <span className="flex items-center gap-2 text-caption">
                    <span className="text-success">✓</span>
                    <Badge tone="neutral" size="sm">
                      Merged
                    </Badge>
                    <span className="font-bold text-foreground">{groupLabel(detail, group)}</span>
                  </span>
                  <span className="text-caption text-muted-foreground">
                    {group.change_ids.map((changeId) => shortId(changeId)).join(" · ")}
                  </span>
                </a>
              </li>
            ))}
            {groups.map((group) => (
              <li key={group.id} className="flex flex-col">
                <div className="flex items-center gap-2 border-t border-border bg-secondary px-3.5 py-2.5">
                  {group.state === "draft" ? (
                    <Badge tone="outline" size="sm">
                      Draft
                    </Badge>
                  ) : (
                    <span className="font-bold text-foreground">{groupLabel(detail, group)}</span>
                  )}
                  <span className="ms-auto text-caption text-muted-foreground">
                    {group.change_ids.length} {group.change_ids.length === 1 ? "change" : "changes"}
                  </span>
                </div>
                <ul>
                  {group.change_ids.map((changeId) => (
                    <ChangeRow
                      key={changeId}
                      path={path}
                      number={number}
                      detail={detail}
                      group={group}
                      changeId={changeId}
                      selected={changeId === selectedId}
                      reviewed={reviewed.has(changeId)}
                    />
                  ))}
                </ul>
              </li>
            ))}
            {groups.length === 0 && (
              <li className="border-t border-border px-3.5 py-2.5 text-caption text-muted-foreground">
                No unmerged changes.
              </li>
            )}
          </ul>
          <p className="border-t bg-secondary px-3.5 py-2 text-caption text-muted-foreground">J / K moves through the stack.</p>
        </Card>

        <div className="flex min-w-0 flex-1 flex-col gap-3">
          {threads instanceof Error && (
            <Card size="sm" className="border-warning/60 px-3.5 py-2.5">
              <p className="text-label font-bold">Comments could not be loaded</p>
              <p className="text-caption text-muted-foreground">{threads.message}</p>
            </Card>
          )}
          {selectedCommit === null || selectedId === null ? (
            <Empty className="border border-dashed border-border bg-card">
              <EmptyHeader>
                <EmptyTitle>No change selected</EmptyTitle>
                <EmptyDescription>The proposal has no unmerged change to show.</EmptyDescription>
              </EmptyHeader>
            </Empty>
          ) : (
            <>
              <Card size="sm" className="gap-2.5 px-4 py-3.5">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="font-mono text-caption text-foreground">○ {selectedId}</span>
                  <span className="text-caption text-muted-foreground">
                    commit {shortId(selectedCommit.commit_id)}
                    {selectedGroup ? ` · ${groupLabel(detail, selectedGroup)}` : ""}
                  </span>
                  {selectedCommit.verified_signer
                    ? <span className="text-caption text-success">✓ signed by {selectedCommit.verified_signer}</span>
                    : selectedCommit.signed && <span className="text-caption text-warning">unverified signature</span>}
                  {selectedCommit.conflicted && (
                    <Badge tone="danger" size="sm">
                      Conflicted
                    </Badge>
                  )}
                  <span className="ms-auto flex items-center gap-2">
                    {neighbours.older ? (
                      <Button size="sm" variant="secondary" render={<a href={href(neighbours.older)} />}>
                        ↑ Older
                      </Button>
                    ) : (
                      <Button size="sm" variant="secondary" disabled>
                        ↑ Older
                      </Button>
                    )}
                    {neighbours.newer ? (
                      <Button size="sm" variant="secondary" render={<a href={href(neighbours.newer)} />}>
                        Newer ↓
                      </Button>
                    ) : (
                      <Button size="sm" variant="secondary" disabled>
                        Newer ↓
                      </Button>
                    )}
                  </span>
                </div>
                <h3 className="text-body font-bold text-foreground">{selectedCommit.description || "(no description)"}</h3>
                {description && <p className="whitespace-pre-wrap text-label">{description}</p>}
                <div className="flex flex-wrap items-center gap-3 text-caption text-muted-foreground">
                  <a
                    href={projectHref(path, "/proposals/[number]/evolution", { number })}
                    className="text-accent"
                  >
                    View in Evolution
                  </a>
                  <span className="ms-auto" />
                  {active && (
                    <MarkReviewedButton
                      path={path}
                      number={number}
                      changeId={selectedId}
                      reviewed={reviewed.has(selectedId)}
                    />
                  )}
                </div>
              </Card>

              <div className="flex flex-wrap items-center gap-3">
                <span className="text-caption text-muted-foreground">
                  {diff ? `${diff.files.length} ${diff.files.length === 1 ? "file" : "files"} in this view` : "No diff"}
                </span>
                {diff && diffStats(diff)}
                <div className="ms-auto flex items-center gap-0.5 rounded-md bg-secondary p-0.5">
                  {(
                    [
                      ["this", "This change only"],
                      ["upto", "Up to this change"],
                      ["group", selectedGroup ? `Whole ${groupLabel(detail, selectedGroup).replace(" · Next to merge", "")}` : "Whole group"],
                    ] as const
                  ).map(([value, label]) => (
                    <a
                      key={value}
                      href={scopeHref(value)}
                      aria-current={scope === value ? "page" : undefined}
                      className={cn(
                        "rounded-sm px-3 py-1 text-caption",
                        scope === value
                          ? "border border-border bg-background text-foreground"
                          : "text-muted-foreground hover:text-foreground",
                      )}
                    >
                      {label}
                    </a>
                  ))}
                </div>
              </div>

              {diffError ? (
                <Problem error={diffError} />
              ) : diff ? (
                <ReviewDiff
                  key={`${scope}:${toCommit}`}
                  path={path}
                  number={number}
                  files={files}
                  threads={threadsInDiff}
                  inlineLines={inlineLines}
                  threadAnchor={headAnchor(detail, toCommit)}
                  toCommit={toCommit}
                  commitDiff={commitDiff}
                  viewed={undefined}
                  viewedEditable={false}
                  layout="stacked"
                  commentable={active}
                />
              ) : null}
            </>
          )}
        </div>
      </ChangeKeyboard>
    </div>
  );
}

function TransitionBadge({ transition }: { transition: string | null }) {
  if (transition === null) return null;
  const tone =
    transition === "rewritten"
      ? "accent"
      : transition === "rebased" || transition === "auto_rebased"
        ? "neutral"
        : transition === "abandoned"
          ? "danger"
          : transition === "merged"
            ? "success"
            : "outline";
  return (
    <Badge tone={tone} size="sm">
      {transition.replace("_", "-")}
    </Badge>
  );
}

function revisionCell(revision: EvolutionRevision) {
  const detail = revision.revision;
  return (
    <div className="flex flex-col gap-0.5">
      <span className="flex items-center gap-1.5">
        <span className="text-label text-foreground">Rev {detail.version}</span>
        {detail.trigger === "group_merged" && (
          <Badge tone="success" size="sm">
            merged
          </Badge>
        )}
      </span>
      <span className="text-caption text-muted-foreground">
        {timeAgo(detail.created_at)} · {detail.actor ?? "unknown"}
      </span>
      <span className="font-mono text-caption text-muted-foreground">
        base {shortId(detail.base_commit_id)} · head {shortId(detail.head_commit_id)}
      </span>
      {!revision.available && (
        <span className="text-caption text-warning-text">stack unavailable</span>
      )}
    </div>
  );
}

function InterdiffCard({
  path,
  number,
  change,
  revisions,
  threads,
}: {
  path: string;
  number: number;
  change: InterdiffChange;
  revisions: EvolutionRevision[];
  threads: DiffThread[] | null;
}) {
  const diff = change.diff;
  const changeThreads =
    threads && diff
      ? threads.filter(
        (thread) =>
          thread.change_id === change.change_id ||
          thread.position?.commit_id === change.new_commit_id,
      )
      : [];
  const addressed = changeThreads.filter((thread) => thread.addressed_in !== null);
  return (
    <Card size="sm" className="gap-0 p-0">
      <div className="flex flex-wrap items-center gap-2 border-b border-border bg-background px-3.5 py-2.5">
        <span className="font-mono text-caption text-foreground">○ {shortId(change.change_id)}</span>
        <span className="text-caption text-muted-foreground">
          {change.old_commit_id ? shortId(change.old_commit_id) : "—"} →{" "}
          {change.new_commit_id ? shortId(change.new_commit_id) : "—"}
        </span>
        <Badge tone={change.status === "changed" ? "accent" : change.status === "removed" ? "danger" : "neutral"} size="sm">
          {interdiffStatusLabel(change.status)}
        </Badge>
        <span className="ms-auto text-caption text-muted-foreground">
          {diff ? `${diff.files.length} ${diff.files.length === 1 ? "file" : "files"}` : "no diff"}
        </span>
      </div>
      {diff === null ? (
        <p className="px-3.5 py-2.5 text-caption text-muted-foreground">
          {change.status === "unchanged" || change.status === "rebase_only"
            ? "No interdiff: the commit is unchanged apart from its parents."
            : "The interdiff stopped before this change."}
        </p>
      ) : (
        <div className="p-2.5">
          <ReviewDiff
            path={path}
            number={number}
            files={diff.files.map((file) => toDiffFile(file, change.change_id))}
            threads={changeThreads.filter((thread) => thread.addressed_in === null)}
            toCommit={change.new_commit_id}
            commitDiff={false}
            viewed={undefined}
            viewedEditable={false}
            layout="stacked"
            commentable={false}
          />
        </div>
      )}
      <AddressedThreads path={path} number={number} threads={addressed} />
      {/* Revisions keep the column order stable; the card only names the ones it spans. */}
      <span className="sr-only">
        {revisions.length} revisions compared
      </span>
    </Card>
  );
}

/**
 * The Evolution tab: the revision matrix, the interdiff between two revisions (`from`/`to`), the
 * rebase-only toggle, per-change interdiffs, and the threads a rewrite made outdated.
 */
export async function ProposalEvolution({ path, detail, searchParams, progress }: ProposalTabProps) {
  const number = detail.proposal.number;
  let evolution: Evolution;
  try {
    evolution = await proposalEvolution(path, number);
  } catch (error) {
    return <Problem error={error} />;
  }

  const versions = evolution.revisions.map((revision) => revision.revision.version);
  const latest = versions.at(-1) ?? 1;
  const requestedTo = Number.parseInt(searchParams.get("to") ?? "", 10);
  const to = versions.includes(requestedTo) ? requestedTo : latest;
  const requestedFrom = Number.parseInt(searchParams.get("from") ?? "", 10);
  const previous = [...versions].reverse().find((version) => version < to) ?? to;
  const from = versions.includes(requestedFrom) && requestedFrom < to ? requestedFrom : previous;
  const hideRebaseOnly = searchParams.get("hide") !== "0";

  const [interdiffResult, threads] = await Promise.all([
    proposalInterdiff(path, number, from, to, hideRebaseOnly).then(
      (interdiff): ProposalInterdiff | Error => interdiff,
      (error: unknown): ProposalInterdiff | Error =>
        error instanceof Error ? error : new Error(String(error)),
    ),
    loadThreads(path, number, versions.includes(to) ? to : null),
  ]);
  const threadList = threads instanceof Error ? null : threads;
  const addressed = addressedThreads(threadList).filter((thread) =>
    thread.original_revision <= from && (thread.addressed_in ?? 0) > from,
  );
  const active = isActiveProposal(detail) && to === latest;
  const totals = interdiffResult instanceof Error ? null : interdiffTotals(interdiffResult);

  return (
    <div className="flex min-w-0 flex-col gap-4">
      <div className="flex flex-wrap items-center gap-3">
        <div className="min-w-0 flex-1">
          <h2 className="text-label font-bold text-foreground">
            {evolution.revisions.length} {evolution.revisions.length === 1 ? "revision" : "revisions"}
          </h2>
          <p className="text-caption text-muted-foreground">
            Each push, rebase, and merge records a revision. The matrix shows where every change
            went; the interdiff shows what a reviewer must read again.
          </p>
        </div>
        {active && (
          <ProposalReview
            path={path}
            detail={detail}
            progress={progress}
            pendingCount={pendingCommentCount(threadList)}
          />
        )}
      </div>
      {threads instanceof Error && (
        <Card size="sm" className="border-warning/60 px-3.5 py-2.5">
          <p className="text-label font-bold">Comments could not be loaded</p>
          <p className="text-caption text-muted-foreground">{threads.message}</p>
        </Card>
      )}

      <Card size="sm" className="gap-0 overflow-x-auto p-0">
        <table className="w-full min-w-[640px] border-collapse text-caption">
          <thead>
            <tr className="border-b border-border bg-secondary">
              <th scope="col" className="w-[300px] px-3.5 py-2.5 text-start align-top font-normal">
                Change
              </th>
              {evolution.revisions.map((revision, index) => (
                <th
                  key={revision.revision.version}
                  scope="col"
                  className={cn(
                    "min-w-[160px] px-3.5 py-2.5 text-start align-top font-normal",
                    index === evolution.revisions.length - 1 && "bg-secondary",
                  )}
                >
                  {revisionCell(revision)}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {evolution.changes.map((change) => (
              <tr key={change.change_id} className="border-b border-border align-top">
                <th scope="row" className="px-3.5 py-2.5 text-start font-normal">
                  <span className="flex flex-col gap-0.5">
                    <span className="font-mono text-foreground">{shortId(change.change_id)}</span>
                    <span className="text-muted-foreground">{change.description || "(no description)"}</span>
                  </span>
                </th>
                {change.cells.map((cell, index) => (
                  <td
                    key={`${change.change_id}:${evolution.revisions[index]?.revision.version ?? index}`}
                    className={cn("px-3.5 py-2.5", index === change.cells.length - 1 && "bg-secondary")}
                  >
                    <span className="flex flex-wrap items-center gap-2">
                      {cell.commit_id ? (
                        <span className="font-mono text-foreground">{shortId(cell.commit_id)}</span>
                      ) : (
                        <span className="text-muted-foreground">—</span>
                      )}
                      <TransitionBadge transition={cell.transition} />
                    </span>
                  </td>
                ))}
              </tr>
            ))}
            {evolution.changes.length === 0 && (
              <tr>
                <td colSpan={evolution.revisions.length + 1} className="px-3.5 py-4 text-muted-foreground">
                  No changes recorded.
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </Card>
      <p className="text-caption text-muted-foreground">
        rewritten: content changed · rebased: new parent, same diff · unchanged: identical commit.
      </p>

      <InterdiffControls
        path={path}
        number={number}
        revisions={evolution.revisions.map((revision) => ({ version: revision.revision.version }))}
        from={from}
        to={to}
        hideRebaseOnly={hideRebaseOnly}
      />

      {interdiffResult instanceof Error ? (
        <Problem error={interdiffResult} />
      ) : (
        <>
          <div className="flex flex-wrap items-center gap-3">
            {totals && <span className="text-caption text-muted-foreground">
              {totals.rewritten} changes rewritten · {totals.rebasedOnly} rebased only · {totals.added} new · {totals.removed} removed ·{" "}
              <span className="text-syntax-string">+{totals.additions}</span>{" "}
              <span className="text-syntax-constant">−{totals.deletions}</span>
            </span>}
            {interdiffResult.truncated && (
              <Badge tone="warning" size="sm">
                Interdiff truncated
              </Badge>
            )}
          </div>

          {interdiffResult.changes.length === 0 ? (
            <Empty className="border border-dashed border-border bg-card">
              <EmptyHeader>
                <EmptyTitle>No interdiff</EmptyTitle>
                <EmptyDescription>These revisions hold the same changes.</EmptyDescription>
              </EmptyHeader>
            </Empty>
          ) : (
            interdiffResult.changes.map((change) => (
              <InterdiffCard
                key={`${change.change_id}:${change.new_commit_id ?? change.old_commit_id ?? ""}`}
                path={path}
                number={number}
                change={change}
                revisions={evolution.revisions}
                threads={threadList?.threads ?? null}
              />
            ))
          )}

          {addressed.length > 0 && (
            <Card size="sm" className="gap-2 px-3.5 py-3">
              <span className="text-label font-bold">Addressed comments</span>
              <p className="text-caption text-muted-foreground">
                {addressed.length} {addressed.length === 1 ? "thread was" : "threads were"} rewritten
                since {from === to ? `rev ${to}` : `rev ${from}`} and is shown beside the change it
                was ported to.
              </p>
            </Card>
          )}
        </>
      )}
    </div>
  );
}


