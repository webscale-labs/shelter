import { revisionDiff, type DiffView as Diff } from "$/reads";
import type { ProposalDetail, ProposalGroup } from "$/proposals/dto";
import type {
  EvolutionRevision,
  InterdiffChange,
} from "$/proposals/evolution";
import type { DiffThread, DiffThreads } from "$/proposals/threads";
import type { ProposalReviewProgress } from "$/proposals/reviews";
import { proposalDiff, proposalEvolution, proposalInterdiff, proposalRangeThreads, proposalThreads } from "$/proposals/rpc";
import { OutlineBar } from "@/components/shell/outline";
import { WithAccount } from "@/components/shell/visiting";
import { LockDiffCards } from "@/components/ci/lock-diff";
import { EmptyState } from "@/components/empty-state";
import { FileIcon, fileIconName } from "@/components/file-icon";
import { LiningFigures } from "@/components/lining-figures";
import { type Failed, Problem, settle } from "@/components/problem";
import { SectionNav } from "@/components/shell/section-nav";
import { Time } from "@/components/time";
import { TooComplex } from "@/components/too-complex";
import { ChangeId } from "@/components/ui/change-id";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { toDiffFile } from "@/lib/diff-files";
import { plural, shortId } from "@/lib/format";
import { commitRev, proposalHref, withSearch } from "@/lib/project-route";
import { cn } from "@/lib/utils";

import { ProposalReview } from "./conversation-controls";
import { CommitSignature } from "./signature";
import {
  AddressedThreads,
  ChangeKeyboard,
  FileTreePanel,
  InterdiffControls,
  MarkReviewedButton,
  ReviewDiff,
  StickyReviewHeader,
} from "./review-mutations";
import {
  addressedThreads,
  changeNeighbours,
  commitOfChange,
  diffAnchor,
  groupLabel,
  groupNumber,
  groupOfChange,
  groupRange,
  interdiffStatusLabel,
  interdiffTotals,
  isActiveState,
  mergedGroups,
  mergedRange,
  pendingCommentCount,
  progressLabel,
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
  /** The page is a visitor's, who can only read. */
  visiting: boolean;
};

/** Threads, with their lines on the sides of a combined diff when they were read for one. */
type LoadedThreads = { threads: DiffThreads; lines: ReadonlyMap<string, number> | null };

/** The threads of the proposal at `revision` (default: the latest); the tab shows a failure. */
function loadThreads(path: string, number: number, revision: number | null = null): Promise<LoadedThreads | Failed> {
  return settle(proposalThreads(path, number, revision).then((threads) => ({ threads, lines: null })));
}

function loadRangeThreads(path: string, number: number, range: { from: string; to: string }): Promise<LoadedThreads | Failed> {
  return settle(proposalRangeThreads(path, number, range.from, range.to).then(({ data, lines }) => ({
    threads: data,
    lines: new Map(lines.map((line) => [line.thread_id, line.line])),
  })));
}

function ThreadsFailed({ message }: { message: string }) {
  return (
    <Card size="sm" className="border-warning/60 px-3.5 py-2.5">
      <p className="text-label font-bold">Comments could not be loaded</p>
      <p className="text-caption text-muted-foreground">{message}</p>
    </Card>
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

export async function ProposalFiles({ path, detail, searchParams, progress, visiting }: ProposalTabProps) {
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
  if (!range) return <Problem message="The proposal's stack could not be read." />;
  // The same exact commit IDs are used for the diff and the thread coordinates.
  const [diff, loaded] = await Promise.all([
    settle(proposalDiff(path, number, range.from, range.to)),
    loadRangeThreads(path, number, range),
  ]);
  if ("failed" in diff) return <Problem message={diff.failed} />;
  const threadList = "failed" in loaded ? null : loaded.threads;
  const scopeGroups = scope ? [scope] : mergedOnly ? merged : unmerged;
  const changesInScope = new Set(scopeGroups.flatMap((group) => group.change_ids));
  const threads = threadList ? threadsFor(threadList, diff, range.to, false).filter((thread) => changesInScope.has(thread.change_id)) : [];
  const inlineLines = "failed" in loaded || loaded.lines === null ? {} : displayedThreadLines(diff.files, threads, loaded.lines);
  const toCommit = range.to;
  const files = diff.files.map((file) => toDiffFile(file));
  // Only the unmerged combined diff of an active proposal is the stack the Viewed marks belong
  // to: groups (merged or not), merged ranges, and closed proposals show the diff read-only.
  const reviewable = isActiveState(detail.proposal.state) && !mergedOnly && (scope === null || scope.state !== "merged");
  const viewedEditable = !visiting && reviewable && scope === null;
  const viewed = viewedEditable ? progress.viewed_files : undefined;
  const unresolved = Object.fromEntries(diff.files.map(({ path }) => [path, 0]));
  for (const thread of threads) if (!thread.resolved) unresolved[thread.file_path]++;

  const filesHref = (group: string | null, nextLayout: "stacked" | "split", file: string | null = null) => {
    const search = new URLSearchParams();
    if (group) search.set("group", group);
    if (file) search.set("file", file);
    if (nextLayout === "split") search.set("layout", "split");
    return withSearch(proposalHref(path, number, "files"), search);
  };

  const header = (
    <div className="flex flex-wrap items-center gap-3">
      <div className="min-w-0">
        <h2 className="text-label font-bold text-foreground">
          {scope
            ? <LiningFigures>{groupLabel(detail, scope)}</LiningFigures>
            : mergedOnly
              ? "All merged groups combined"
              : merged.length > 0
                ? "All unmerged changes combined"
                : "All changes combined"}
        </h2>
        <p className="flex flex-wrap items-center gap-x-1.5 text-caption text-muted-foreground">
          <span>
            {mergedOnly && `What landed in ${detail.proposal.to_bookmark} · `}{changesInScope.size} {plural(changesInScope.size, "change")} ·
          </span>
          {diff.from ? (
            <ChangeId id={diff.from.commitId} prefixLength={0} aria-label="Copy base commit ID" className="text-caption" />
          ) : (
            <span>several bases</span>
          )}
          <span aria-hidden>→</span>
          <ChangeId id={range.to} prefixLength={0} aria-label="Copy head commit ID" className="text-caption" />
          {!diff.tooComplex && <span aria-hidden>·</span>}
          {!diff.tooComplex && diffStats(diff)}
        </p>
      </div>
      {(detail.groups.length > 1 || merged.length > 0) && (
        <SectionNav
          label="Diff scope"
          size="lg"
          active={scope ? scope.id : "all"}
          items={[
            { id: "all", label: mergedOnly ? "All merged" : "All unmerged", href: filesHref(null, layout) },
            ...detail.groups.map((group) => ({
              id: group.id,
              label: <LiningFigures>{`${group.state === "merged" ? "✓ " : ""}Group ${groupNumber(detail, group)}`}</LiningFigures>,
              href: filesHref(group.id, layout),
            })),
          ]}
        />
      )}
      <div className="ms-auto flex flex-wrap items-center gap-3">
        <SectionNav
          label="Diff layout"
          size="lg"
          active={layout}
          items={[
            { id: "stacked", label: "Unified", href: filesHref(scope?.id ?? null, "stacked", focus) },
            { id: "split", label: "Split", href: filesHref(scope?.id ?? null, "split", focus) },
          ]}
        />
        {reviewable && (
          <WithAccount>
            <ProposalReview
              path={path}
              detail={detail}
              progress={progress}
              group={scope ?? undefined}
              pendingCount={pendingCommentCount(threadList)}
              size="xl"
            />
          </WithAccount>
        )}
      </div>
    </div>
  );

  return (
    <StickyReviewHeader header={header}>
      <div className="flex min-w-0 flex-col items-start gap-4 lg:flex-row">
        {!diff.tooComplex && <FileTreePanel
          files={diff.files.map((file) => ({
            path: file.path,
            additions: file.additions,
            deletions: file.deletions,
            // Diffs carry no executable bit, so a file is picked by its name alone.
            icon: <FileIcon icon={fileIconName(file.path.split("/").at(-1) ?? file.path, false)} />,
          }))}
          folderIcon={<FileIcon icon="_folder" />}
          viewed={viewed ?? []}
          unresolved={unresolved}
          focus={focus}
          title={`${diff.files.length} ${plural(diff.files.length, "file")}`}
          summary={viewedEditable ? viewedLabel(progress) : undefined}
        />}
        <div className="flex min-w-0 flex-1 flex-col gap-3 max-lg:w-full">
          {"failed" in loaded && <ThreadsFailed message={loaded.failed} />}
          {diff.tooComplex ? <TooComplex diff={diff} since={range.from} /> : diff.files.length === 0 ? (
            <EmptyState title="No changes">This scope changes no files against its base.</EmptyState>
          ) : (
            <>
              <LockDiffCards diffs={diff.lockDiffs} />
              <ReviewDiff
                key={`${diff.from?.commitId}:${range.to}`}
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
            </>
          )}
        </div>
      </div>
    </StickyReviewHeader>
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
  const href = withSearch(proposalHref(path, number, "changes"), new URLSearchParams({ change: changeId }));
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
          <CommitSignature commit={commit} />
          {commit.conflicted && <span className="text-destructive">conflicted</span>}
        </span>
      </a>
    </li>
  );
}

export async function ProposalChanges({ path, detail, searchParams, progress, visiting }: ProposalTabProps) {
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
  let problem: string | null = null;
  const commitDiff = scope === "this";
  let range: { from: string; to: string } | null = null;
  if (selectedCommit) {
    if (scope === "group") {
      range = selectedGroup && groupRange(detail, selectedGroup);
      if (range === null) problem = "This group's stack could not be read.";
    } else if (scope === "upto") {
      // The stack up to and including the selected change, against the target.
      const from = detail.proposal.base_commit_id;
      if (from) range = { from, to: selectedCommit.commit_id };
      else problem = "The proposal's base could not be read.";
    }
    if (problem === null) {
      const read = await settle(range
        ? proposalDiff(path, number, range.from, range.to)
        : revisionDiff(path, commitRev(selectedCommit.commit_id)));
      if ("failed" in read) problem = read.failed;
      else diff = read;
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
  const loaded = range && diff ? await loadRangeThreads(path, number, range) : await loadThreads(path, number);
  const threadList = "failed" in loaded ? null : loaded.threads;
  const selectedIndex = changes.findIndex((change) => change.changeId === selectedId);
  const scopedChanges = new Set(scope === "group" ? selectedGroup?.change_ids : changes.slice(0, selectedIndex + 1).map((change) => change.changeId));
  const threadsInDiff = diff && threadList ? threadsFor(threadList, diff, toCommit, commitDiff)
    .filter((thread) => commitDiff || scopedChanges.has(thread.change_id)) : [];
  const inlineLines = diff && !("failed" in loaded) && loaded.lines !== null
    ? displayedThreadLines(diff.files, threadsInDiff, loaded.lines)
    : undefined;
  const reviewed = new Set(progress.reviewed_changes);
  const active = isActiveState(detail.proposal.state);
  // A visitor has none. A user sees the text once their page loads, in the place that it keeps free.
  const reviewedSoFar = <span className={visiting ? "invisible hidden account:inline" : undefined}>{progressLabel(progress)}</span>;

  const neighbours = selectedId ? changeNeighbours(detail, selectedId) : { older: null, newer: null };
  const href = (changeId: string, nextScope = scope) =>
    withSearch(proposalHref(path, number, "changes"), new URLSearchParams({ change: changeId, scope: nextScope }));
  const scopeHref = (nextScope: "this" | "upto" | "group") => href(selectedId ?? "", nextScope);
  const merged = mergedGroups(detail);

  return (
    <div className="flex min-w-0 flex-col gap-4">
      <div className="flex flex-wrap items-center gap-3">
        <div className="min-w-0 flex-1">
          <h2 className="text-label font-bold text-foreground">
            {groups.length} {plural(groups.length, "group")} · oldest first
          </h2>
          <p className="text-caption text-muted-foreground">{reviewedSoFar}</p>
        </div>
        {active && groups.length > 0 && selectedGroup?.state !== "merged" && (
          <WithAccount>
            <ProposalReview
              path={path}
              detail={detail}
              progress={progress}
              group={selectedGroup ?? undefined}
              pendingCount={pendingCommentCount(threadList)}
              size="xl"
            />
          </WithAccount>
        )}
      </div>

      <ChangeKeyboard older={neighbours.older ? href(neighbours.older) : null} newer={neighbours.newer ? href(neighbours.newer) : null}>
        <Card size="sm" className="w-full gap-0 p-0 lg:w-[300px] lg:shrink-0">
          <div className="flex items-center gap-2 px-3.5 py-2.5">
            <span className="text-label font-bold">{groups.length} {plural(groups.length, "group")}</span>
            <span className="ms-auto text-caption text-muted-foreground">{reviewedSoFar}</span>
          </div>
          <div className="border-t border-border px-3.5 py-2.5 text-caption text-muted-foreground">
            All unmerged changes ({changes.length})
          </div>
          <div className="border-t border-border px-3.5 py-2.5 font-mono text-caption text-muted-foreground">
            {detail.proposal.to_bookmark}{detail.fork_commit_id && ` · base ${shortId(detail.fork_commit_id)}`}
          </div>
          <ul className="flex flex-col">
            {merged.map((group) => (
              <li key={group.id} className="border-t border-border bg-card-muted px-3.5 py-2.5">
                <a
                  href={withSearch(proposalHref(path, number, "files"), new URLSearchParams({ group: group.id }))}
                  className="flex flex-col gap-0.5"
                >
                  <span className="flex items-center gap-2 text-caption">
                    <span className="text-success">✓</span>
                    <Badge tone="neutral" size="sm">
                      Merged
                    </Badge>
                    <span className="font-bold text-foreground"><LiningFigures>{groupLabel(detail, group)}</LiningFigures></span>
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
                    <span className="font-bold text-foreground"><LiningFigures>{groupLabel(detail, group)}</LiningFigures></span>
                  )}
                  <span className="ms-auto text-caption text-muted-foreground">
                    {group.change_ids.length} {plural(group.change_ids.length, "change")}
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
        </Card>

        <div className="flex min-w-0 flex-1 flex-col gap-3 max-lg:w-full">
          {"failed" in loaded && <ThreadsFailed message={loaded.failed} />}
          {selectedCommit === null || selectedId === null ? (
            <EmptyState title="No change selected">The proposal has no unmerged change to show.</EmptyState>
          ) : (
            <>
              <Card size="sm" className="gap-2.5 px-4 py-3.5">
                <div className="flex flex-wrap items-center gap-2">
                  <ChangeId id={selectedId} prefixLength={0} className="text-caption" />
                  <span className="text-caption text-muted-foreground">commit</span>
                  <ChangeId id={selectedCommit.commit_id} prefixLength={0} aria-label="Copy commit ID" className="text-caption" />
                  {selectedGroup && <span className="text-caption text-muted-foreground">· <LiningFigures>{groupLabel(detail, selectedGroup)}</LiningFigures></span>}
                  <CommitSignature commit={selectedCommit} className="text-caption" originals />
                  {selectedCommit.conflicted && (
                    <Badge tone="danger" size="sm">
                      Conflicted
                    </Badge>
                  )}
                  <span className="ms-auto flex items-center gap-2">
                    {neighbours.older ? (
                      <Button size="sm" variant="secondary" render={<a href={href(neighbours.older)} />}>
                        Older
                      </Button>
                    ) : (
                      <Button size="sm" variant="secondary" disabled>
                        Older
                      </Button>
                    )}
                    {neighbours.newer ? (
                      <Button size="sm" variant="secondary" render={<a href={href(neighbours.newer)} />}>
                        Newer
                      </Button>
                    ) : (
                      <Button size="sm" variant="secondary" disabled>
                        Newer
                      </Button>
                    )}
                  </span>
                </div>
                <h3 className="text-body font-bold text-foreground">{selectedCommit.description || "(no description)"}</h3>
                {description && <p className="whitespace-pre-wrap text-label">{description}</p>}
                <div className="flex flex-wrap items-center gap-3 text-caption text-muted-foreground">
                  <WithAccount>
                    <a
                      href={proposalHref(path, number, "evolution")}
                      className="text-accent"
                    >
                      View in Evolution
                    </a>
                  </WithAccount>
                  <span className="ms-auto" />
                  {active && (visiting ? <OutlineBar className="hidden h-7 w-38 rounded-sm account:block" /> : (
                    <MarkReviewedButton
                      path={path}
                      number={number}
                      changeId={selectedId}
                      reviewed={reviewed.has(selectedId)}
                    />
                  ))}
                </div>
              </Card>

              <div className="flex flex-wrap items-center gap-3">
                <span className="text-caption text-muted-foreground">
                  {diff && !diff.tooComplex ? `${diff.files.length} ${plural(diff.files.length, "file")} in this view` : "No diff"}
                </span>
                {diff && !diff.tooComplex && diffStats(diff)}
                <SectionNav
                  label="Diff scope"
                  size="lg"
                  scroll
                  className="ms-auto min-w-0 max-w-full"
                  active={scope}
                  items={[
                    { id: "this", label: "This change only", href: scopeHref("this") },
                    { id: "upto", label: "Up to this change", href: scopeHref("upto") },
                    { id: "group", label: <LiningFigures>{selectedGroup ? `Whole ${groupLabel(detail, selectedGroup).replace(" · Next to merge", "")}` : "Whole group"}</LiningFigures>, href: scopeHref("group") },
                  ]}
                />
              </div>

              {problem ? (
                <Problem message={problem} />
              ) : diff?.tooComplex ? (
                <TooComplex diff={diff} since={range?.from} />
              ) : diff ? (
                <>
                  <LockDiffCards diffs={diff.lockDiffs} />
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
                </>
              ) : null}
            </>
          )}
        </div>
      </ChangeKeyboard>
    </div>
  );
}

/** What each transition of the revision matrix means, in the order the legend lists them. */
const transitionMeanings = {
  new: "first seen in this revision",
  unchanged: "same commit",
  rebased: "new parents, same diff",
  auto_rebased: "rebased by Shelter after a merge",
  rewritten: "content changed",
  merged: "landed with its group",
  abandoned: "left the stack",
} as const;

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
        <span className="text-label text-foreground"><LiningFigures>{`Rev ${detail.version}`}</LiningFigures></span>
        {detail.trigger === "group_merged" && (
          <Badge tone="success" size="sm">
            merged
          </Badge>
        )}
      </span>
      <span className="text-caption text-muted-foreground">
        <Time value={detail.created_at} /> · {detail.actor ?? "unknown"}
      </span>
      <span className="flex flex-wrap items-center gap-1 text-caption text-muted-foreground">
        base <ChangeId id={detail.base_commit_id} prefixLength={0} aria-label="Copy base commit ID" className="text-caption" />
        · head <ChangeId id={detail.head_commit_id} prefixLength={0} aria-label="Copy head commit ID" className="text-caption" />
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
  threads,
}: {
  path: string;
  number: number;
  change: InterdiffChange;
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
    // `overflow-clip` keeps the header's square corners inside the rounded border without making a
    // scroll container, so the diff's sticky file headers still stick.
    <Card size="sm" className="gap-0 overflow-clip p-0">
      <div className="flex flex-wrap items-center gap-2 border-b border-border bg-background px-3.5 py-2.5">
        <ChangeId id={change.change_id} prefixLength={0} className="text-caption" />
        <span className="flex items-center gap-1 text-caption text-muted-foreground">
          {change.old_commit_id ? <ChangeId id={change.old_commit_id} prefixLength={0} aria-label="Copy old commit ID" className="text-caption" /> : "—"}
          <span aria-hidden>→</span>
          {change.new_commit_id ? <ChangeId id={change.new_commit_id} prefixLength={0} aria-label="Copy new commit ID" className="text-caption" /> : "—"}
        </span>
        <Badge tone={change.status === "changed" ? "accent" : change.status === "removed" ? "danger" : "neutral"} size="sm">
          {interdiffStatusLabel(change.status)}
        </Badge>
        <span className="ms-auto text-caption text-muted-foreground">
          {diff && !diff.tooComplex ? `${diff.files.length} ${plural(diff.files.length, "file")}` : "no diff"}
        </span>
      </div>
      {diff === null ? (
        <p className="px-3.5 py-2.5 text-caption text-muted-foreground">
          {change.status === "unchanged" || change.status === "rebase_only"
            ? "No interdiff: the commit is unchanged apart from its parents."
            : "The interdiff stopped before this change."}
        </p>
      ) : diff.tooComplex ? (
        <div className="p-2.5"><TooComplex diff={diff} interdiff={diff.from !== null} /></div>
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
    </Card>
  );
}

export async function ProposalEvolution({ path, detail, searchParams }: ProposalTabProps) {
  const number = detail.proposal.number;
  const evolution = await settle(proposalEvolution(path, number));
  if ("failed" in evolution) return <Problem message={evolution.failed} />;

  const versions = evolution.revisions.map((revision) => revision.revision.version);
  const latest = versions.at(-1) ?? 1;
  const requestedTo = Number.parseInt(searchParams.get("to") ?? "", 10);
  const to = versions.includes(requestedTo) ? requestedTo : latest;
  const requestedFrom = Number.parseInt(searchParams.get("from") ?? "", 10);
  const previous = [...versions].reverse().find((version) => version < to) ?? to;
  const from = versions.includes(requestedFrom) && requestedFrom < to ? requestedFrom : previous;
  const hideRebaseOnly = searchParams.get("hide") !== "0";

  const [interdiffResult, loaded] = await Promise.all([
    settle(proposalInterdiff(path, number, from, to, hideRebaseOnly)),
    loadThreads(path, number, versions.includes(to) ? to : null),
  ]);
  const threadList = "failed" in loaded ? null : loaded.threads;
  const addressed = addressedThreads(threadList).filter((thread) =>
    thread.original_revision <= from && (thread.addressed_in ?? 0) > from,
  );
  const totals = "failed" in interdiffResult ? null : interdiffTotals(interdiffResult);
  const transitions = new Set(evolution.changes.flatMap((change) => change.cells.map((cell) => cell.transition)));
  const legend = Object.entries(transitionMeanings).filter(([transition]) => transitions.has(transition as keyof typeof transitionMeanings));

  return (
    <div className="flex min-w-0 flex-col gap-4">
      <h2 className="text-label font-bold text-foreground">
        <LiningFigures>{`${evolution.revisions.length} ${plural(evolution.revisions.length, "revision")}`}</LiningFigures>
      </h2>
      {"failed" in loaded && <ThreadsFailed message={loaded.failed} />}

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
                    <ChangeId id={change.change_id} prefixLength={0} className="self-start text-caption" />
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
                        <ChangeId id={cell.commit_id} prefixLength={0} aria-label="Copy commit ID" className="text-caption" />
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
      {legend.length > 0 && (
        <ul aria-label="Transitions" className="flex flex-wrap items-center gap-x-4 gap-y-1.5 text-caption text-muted-foreground">
          {legend.map(([transition, meaning]) => (
            <li key={transition} className="flex items-center gap-1.5">
              <TransitionBadge transition={transition} />
              {meaning}
            </li>
          ))}
        </ul>
      )}

      <InterdiffControls
        path={path}
        number={number}
        versions={versions}
        from={from}
        to={to}
        hideRebaseOnly={hideRebaseOnly}
      />

      {"failed" in interdiffResult ? (
        <Problem message={interdiffResult.failed} />
      ) : (
        <>
          <div className="flex flex-wrap items-center gap-3">
            {totals && <span className="text-caption text-muted-foreground">
              {totals.rewritten} {plural(totals.rewritten, "change")} rewritten · {totals.rebasedOnly} rebased only · {totals.added} new · {totals.removed} removed ·{" "}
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
            <EmptyState title="No interdiff">These revisions hold the same changes.</EmptyState>
          ) : (
            interdiffResult.changes.map((change) => (
              <InterdiffCard
                key={`${change.change_id}:${change.new_commit_id ?? change.old_commit_id ?? ""}`}
                path={path}
                number={number}
                change={change}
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


