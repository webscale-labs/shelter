import { type ReactNode, Suspense } from "react";

import { type CompareChange, type CompareChanges, type CompareSection, compareChanges } from "$/compare";
import { type DiffView as Diff, type ProjectRefs, compareRevisions, projectRefs, resolveRevision } from "$/reads";
import { DiffFiles, Problem } from "@/components/project-commits";
import { Button } from "@/components/ui/button";
import { Card, CardTitle } from "@/components/ui/card";
import { ChangeId } from "@/components/ui/change-id";
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { Input } from "@/components/ui/input";
import { SkeletonBox, SkeletonSuspense } from "@/components/ui/skeleton";
import { commitHref, commitRev, compareHref, isBareSymbol, isRangeOperand, projectHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

/** The rows of a section shown before its `⋯ N more changes` row. */
const VISIBLE_ROWS = 2;

/** The id of the datalist of tags and bookmarks that both pickers suggest. */
const REFS_LIST = "compare-refs";

type CompareTab = "changes" | "files";

/**
 * The search params of the Compare page: `from` and `to` as the user typed them, the full commit
 * IDs they resolved to (`fromId`, `toId`), and the tab.
 */
export type CompareQuery = {
  from: string;
  to: string;
  fromId: string | null;
  toId: string | null;
  tab: CompareTab;
};

/** The comparison of a URL with both pins: the commits every read of the page names. */
type Pinned = { fromId: string; toId: string };

export function compareQuery(searchParams: { get(name: string): string | null }): CompareQuery {
  const pin = (name: string) => {
    const value = searchParams.get(name)?.trim().toLowerCase() ?? "";
    return /^[0-9a-f]{40,128}$/.test(value) ? value : null;
  };
  return {
    from: searchParams.get("from")?.trim() ?? "",
    to: searchParams.get("to")?.trim() ?? "",
    fromId: pin("fromId"),
    toId: pin("toId"),
    tab: searchParams.get("tab") === "files" ? "files" : "changes",
  };
}

/**
 * Pins a comparison that names both sides without both commit IDs: the URL of the same
 * comparison with the IDs that the unpinned sides resolve to now, or the error of a side that
 * does not resolve to one commit. `null` when there is nothing to pin.
 */
export async function pinCompare(
  path: string,
  query: CompareQuery,
): Promise<{ kind: "redirect"; href: string } | { kind: "error"; error: unknown } | null> {
  if (!query.from || !query.to || (query.fromId && query.toId)) return null;
  const pin = async (id: string | null, rev: string) => id ?? (await resolveRevision(path, rev)).commit.commitId;
  try {
    const [fromId, toId] = await Promise.all([pin(query.fromId, query.from), pin(query.toId, query.to)]);
    return { kind: "redirect", href: compareHref(path, { ...query, fromId, toId }) };
  } catch (error) {
    return { kind: "error", error };
  }
}

/**
 * The Compare page: `/{owner}/{project}/compare?from=&to=&fromId=&toId=&tab=` lists the changes of
 * the revset `from..to`, grouped by the proposal that merged them (`tab=changes`), or the tree diff
 * from `from` to `to` (`tab=files`). Every read names the pinned commits, so the link keeps its
 * meaning when the refs move. `problem` is the error of pinning the sides.
 */
export function ProjectCompare({
  path,
  query,
  problem,
}: {
  path: string;
  query: CompareQuery;
  problem: { error: unknown } | null;
}) {
  // Both the pickers' suggestions and the sidebar's title read the refs; a failed read only
  // leaves them out.
  const refs = projectRefs(path).catch(() => null);
  const pinned: Pinned | null = query.fromId && query.toId ? { fromId: query.fromId, toId: query.toId } : null;
  const labels = sideLabels(query);
  return (
    <div className="flex min-w-0 flex-col gap-3">
      <header className="flex min-w-0 flex-col gap-2.5">
        <h1 className="font-display text-lead text-foreground">Compare</h1>
        <ComparePickers path={path} query={query} labels={labels} pinned={pinned} refs={refs} />
      </header>
      {problem ? (
        <CompareLayout main={<Problem error={problem.error} />} />
      ) : pinned ? (
        <SkeletonSuspense
          key={`${path}\n${pinned.fromId}\n${pinned.toId}\n${query.tab}`}
          label="Loading the comparison"
          skeleton={
            <CompareBody
              path={path}
              query={query}
              labels={labels}
              data={SAMPLE}
              releases={false}
              files={<SkeletonBox className="h-64 w-full" />}
            />
          }
        >
          <LoadedCompare path={path} query={query} pinned={pinned} labels={labels} refs={refs} />
        </SkeletonSuspense>
      ) : (
        <CompareLayout
          main={
            <Empty className="border border-dashed border-border bg-card">
              <EmptyHeader>
                <EmptyTitle>Pick two revisions</EmptyTitle>
                <EmptyDescription>
                  Choose where to start and where to end, such as two tags, to see the changes and files between them.
                </EmptyDescription>
              </EmptyHeader>
            </Empty>
          }
        />
      )}
    </div>
  );
}

/** The labels of the sides: as typed, or the short commit ID of a side pinned without one. */
function sideLabels(query: CompareQuery): { from: string; to: string } {
  return {
    from: query.from || (query.fromId?.slice(0, 12) ?? ""),
    to: query.to || (query.toId?.slice(0, 12) ?? ""),
  };
}

function ComparePickers({
  path,
  query,
  labels,
  pinned,
  refs,
}: {
  path: string;
  query: CompareQuery;
  labels: { from: string; to: string };
  pinned: Pinned | null;
  refs: Promise<ProjectRefs | null>;
}) {
  return (
    <div className="flex min-w-0 flex-col gap-2.5 md:flex-row md:flex-wrap md:items-center">
      {/* A new pair of revisions drops the old pins; the page pins them again. */}
      <form
        method="get"
        action={projectHref(path, "/compare")}
        className="grid min-w-0 grid-cols-[minmax(0,1fr)_auto_minmax(0,1fr)] items-end gap-x-2 gap-y-2.5 md:flex md:items-center md:gap-2.5"
      >
        <RevisionPicker name="from" label="From" value={labels.from} placeholder="trunk()" />
        <span aria-hidden className="pb-1.5 text-label text-muted-foreground md:pb-0">
          →
        </span>
        <RevisionPicker name="to" label="To" value={labels.to} placeholder="bookmark" />
        {query.tab === "files" && <input type="hidden" name="tab" value="files" />}
        <Button type="submit" variant="secondary" size="sm" className="col-span-3 w-fit">
          Compare
        </Button>
        <Suspense fallback={null}>
          <RefOptions refs={refs} />
        </Suspense>
      </form>
      {(pinned || (labels.from && labels.to)) && (
        <div className="flex min-w-0 flex-wrap items-center gap-2.5">
          {pinned && (
            <Button
              variant="secondary"
              size="sm"
              render={
                <a
                  href={compareHref(path, {
                    from: query.to,
                    to: query.from,
                    fromId: pinned.toId,
                    toId: pinned.fromId,
                    tab: query.tab,
                  })}
                />
              }
            >
              ⇄ Swap
            </Button>
          )}
          {labels.from && labels.to && (
            <p className="min-w-0 font-mono text-caption whitespace-pre-wrap break-all text-muted-foreground">
              {`revset  ${[labels.from, labels.to].map((side) => (isRangeOperand(side) ? side : `(${side})`)).join("..")}`}
            </p>
          )}
        </div>
      )}
    </div>
  );
}

/** A free revision field styled as a select, suggesting the project's tags and bookmarks. */
function RevisionPicker({
  name,
  label,
  value,
  placeholder,
}: {
  name: string;
  label: string;
  value: string;
  placeholder: string;
}) {
  return (
    <label className="flex min-w-0 flex-col gap-1.5">
      <span className="text-caption text-muted-foreground md:sr-only">{label}</span>
      <span className="relative block md:w-44">
        <Input
          key={value}
          name={name}
          defaultValue={value}
          placeholder={placeholder}
          list={REFS_LIST}
          autoComplete="off"
          autoCapitalize="none"
          spellCheck={false}
          className="pe-7 font-mono"
        />
        <span
          aria-hidden
          className="pointer-events-none absolute inset-y-0 end-2 flex items-center text-caption text-muted-foreground"
        >
          ▾
        </span>
      </span>
    </label>
  );
}

async function RefOptions({ refs }: { refs: Promise<ProjectRefs | null> }) {
  const loaded = await refs;
  if (!loaded) return null;
  const options = [
    ...loaded.tags.map((ref) => ({ name: ref.name, kind: "tag" })),
    ...loaded.bookmarks.map((ref) => ({ name: ref.name, kind: "bookmark" })),
  ];
  return (
    <datalist id={REFS_LIST}>
      {options.map(({ name, kind }) => (
        <option key={`${kind}:${name}`} value={isBareSymbol(name) ? name : JSON.stringify(name)} label={kind} />
      ))}
    </datalist>
  );
}

async function LoadedCompare({
  path,
  query,
  pinned,
  labels,
  refs,
}: {
  path: string;
  query: CompareQuery;
  pinned: Pinned;
  labels: { from: string; to: string };
  refs: Promise<ProjectRefs | null>;
}) {
  let data: CompareChanges;
  let loadedRefs: ProjectRefs | null;
  try {
    [data, loadedRefs] = await Promise.all([
      compareChanges(path, commitRev(pinned.fromId), commitRev(pinned.toId)),
      refs,
    ]);
  } catch (error) {
    return <CompareLayout main={<Problem error={error} />} />;
  }
  const tags = new Set(loadedRefs?.tags.map((tag) => tag.name));
  return (
    <CompareBody
      path={path}
      query={query}
      labels={labels}
      data={data}
      releases={tags.has(labels.from) && tags.has(labels.to)}
      files={
        <SkeletonSuspense label="Loading the changed files" skeleton={<SkeletonBox className="h-64 w-full" />}>
          <LoadedFiles path={path} pinned={pinned} />
        </SkeletonSuspense>
      }
    />
  );
}

async function LoadedFiles({ path, pinned }: { path: string; pinned: Pinned }) {
  let diff: Diff;
  try {
    diff = await compareRevisions(path, commitRev(pinned.fromId), commitRev(pinned.toId));
  } catch (error) {
    return <Problem error={error} />;
  }
  return <DiffFiles diff={diff} empty="Both revisions have the same files." />;
}

function CompareBody({
  path,
  query,
  labels,
  data,
  releases,
  files,
}: {
  path: string;
  query: CompareQuery;
  labels: { from: string; to: string };
  data: CompareChanges;
  /** Both sides are tags. */
  releases: boolean;
  /** The Files tab's content. */
  files: ReactNode;
}) {
  return (
    <>
      <Summary data={data} />
      <CompareLayout
        main={
          <>
            <CompareTabs path={path} query={query} data={data} />
            {query.tab === "files" ? files : <ChangeSections path={path} labels={labels} data={data} />}
          </>
        }
        stats={<StatsCard data={data} releases={releases} />}
      />
    </>
  );
}

/** The page's columns: the content, then a 300px sidebar that folds below it on a phone. */
function CompareLayout({ main, stats }: { main: ReactNode; stats?: ReactNode }) {
  return (
    <div className="grid min-w-0 items-start gap-4 md:grid-cols-[minmax(0,1fr)_300px]">
      <div className="flex min-w-0 flex-col gap-3.5">{main}</div>
      <aside aria-label="About this comparison" className="flex min-w-0 flex-col gap-2.5">
        <Card size="sm" className="max-md:order-last">
          <CardTitle>Compare anything</CardTitle>
          <p className="text-caption text-foreground">
            Either side can be a tag, a bookmark, a change ID or any revset. The link is pinned to both commits, so
            it never changes meaning.
          </p>
        </Card>
        {stats}
      </aside>
    </div>
  );
}

const numbers = new Intl.NumberFormat("en-US");

function count(value: number): string {
  return numbers.format(value);
}

function plural(value: number, noun: string): string {
  return value === 1 ? noun : `${noun}s`;
}

/** `12 changes · 3 proposals · 41 files · +1,204 −388 · both ends signed`. */
function Summary({ data }: { data: CompareChanges }) {
  const signed =
    data.fromSigner && data.toSigner
      ? "both ends signed"
      : data.fromSigner
        ? "from end signed"
        : data.toSigner
          ? "to end signed"
          : null;
  const signers = [data.fromSigner && `from by ${data.fromSigner}`, data.toSigner && `to by ${data.toSigner}`]
    .filter(Boolean)
    .join(", ");
  const parts = [
    `${count(data.changeCount)}${data.more ? "+" : ""} ${plural(data.changeCount, "change")}`,
    `${count(data.proposalsMerged)} ${plural(data.proposalsMerged, "proposal")}`,
    `${count(data.filesChanged)}${data.statsTruncated ? "+" : ""} ${plural(data.filesChanged, "file")}`,
    `+${count(data.additions)} −${count(data.deletions)}`,
  ];
  return (
    <p className="mb-2 text-caption text-muted-foreground">
      {parts.join(" · ")}
      {signed && <span title={`Signed ${signers}`}> · {signed}</span>}
    </p>
  );
}

/** The Changes and Files tabs: links that keep the pins and switch `tab`. */
function CompareTabs({ path, query, data }: { path: string; query: CompareQuery; data: CompareChanges }) {
  const tabs: [CompareTab, string, string][] = [
    ["changes", "Changes", `${count(data.changeCount)}${data.more ? "+" : ""}`],
    ["files", "Files", `${count(data.filesChanged)}${data.statsTruncated ? "+" : ""}`],
  ];
  return (
    <nav aria-label="Comparison views" className="inline-flex w-fit gap-0.5 rounded-md bg-secondary p-0.5">
      {tabs.map(([tab, label, total]) => {
        const active = tab === query.tab;
        return (
          <a
            key={tab}
            href={compareHref(path, { ...query, tab })}
            aria-current={active ? "page" : undefined}
            className={cn(
              "inline-flex h-7 items-center gap-1.5 rounded-sm border px-3 text-label whitespace-nowrap",
              "focus-ring outline-transparent focus-visible:outline-ring",
              "transition-[outline-width,outline-offset,var(--theme-color-properties)] duration-base ease-out",
              active
                ? "border-border bg-background text-foreground"
                : "border-transparent text-muted-foreground hover:text-foreground",
            )}
          >
            {label}
            <span className="text-caption text-muted-foreground tabular-nums">{total}</span>
          </a>
        );
      })}
    </nav>
  );
}

function ChangeSections({
  path,
  labels,
  data,
}: {
  path: string;
  labels: { from: string; to: string };
  data: CompareChanges;
}) {
  if (data.sections.length === 0) {
    return (
      <Empty className="border border-dashed border-border bg-card">
        <EmptyHeader>
          <EmptyTitle>No changes</EmptyTitle>
          <EmptyDescription>
            <span className="font-mono">{labels.to}</span> has no changes that{" "}
            <span className="font-mono">{labels.from}</span> lacks.
          </EmptyDescription>
        </EmptyHeader>
      </Empty>
    );
  }
  // A proposal whose groups landed in several sections numbers each one.
  const sectionsOf = new Map<number, number>();
  for (const { group } of data.sections) {
    if (group) sectionsOf.set(group.proposalNumber, (sectionsOf.get(group.proposalNumber) ?? 0) + 1);
  }
  const seen = new Map<number, number>();
  return (
    <>
      {data.sections.map((section, index) => {
        let groupNumber: number | null = null;
        if (section.group && (sectionsOf.get(section.group.proposalNumber) ?? 0) > 1) {
          const ordinal = (seen.get(section.group.proposalNumber) ?? 0) + 1;
          seen.set(section.group.proposalNumber, ordinal);
          groupNumber = section.group.mergeOrder ?? ordinal;
        }
        return (
          <SectionCard
            key={section.changes[0]?.commit.commitId ?? index}
            path={path}
            section={section}
            groupNumber={groupNumber}
          />
        );
      })}
      {data.more && (
        <p className="text-caption text-muted-foreground">
          Only the first {count(data.changeCount)} changes are listed.
        </p>
      )}
    </>
  );
}

function SectionCard({
  path,
  section,
  groupNumber,
}: {
  path: string;
  section: CompareSection;
  /** The group's number when its proposal has several sections. */
  groupNumber: number | null;
}) {
  const { group, changes } = section;
  const shown = changes.slice(0, VISIBLE_ROWS);
  const rest = changes.slice(VISIBLE_ROWS);
  const headerClass = "flex min-w-0 items-center gap-2 border-b bg-background px-3.5 py-2 text-caption font-bold text-foreground";
  return (
    <Card size="sm" className="gap-0 overflow-hidden p-0">
      {group ? (
        <a
          href={projectHref(path, "/proposals/[number]", { number: group.proposalNumber })}
          title={`#${group.proposalNumber} ${group.proposalTitle}`}
          className={cn(headerClass, "focus-ring outline-transparent hover:underline focus-visible:outline-ring")}
        >
          <span aria-hidden className="text-label">
            ⇢
          </span>
          <span className="min-w-0 truncate">
            <span className="font-mono">{group.sourceRef}</span>
            {group.mergedBy && ` · merged by ${group.mergedBy}`}
            {groupNumber !== null && ` · group ${groupNumber}`}
          </span>
        </a>
      ) : (
        <div className={headerClass}>
          <span aria-hidden className="text-label">
            ⇢
          </span>
          <span className="min-w-0 truncate">Pushed directly</span>
        </div>
      )}
      <ul className="divide-y divide-border">
        {shown.map((change) => (
          <ChangeRow key={change.commit.commitId} path={path} change={change} />
        ))}
      </ul>
      {rest.length > 0 && (
        <Collapsible>
          <CollapsibleContent>
            <ul className="divide-y divide-border border-t">
              {rest.map((change) => (
                <ChangeRow key={change.commit.commitId} path={path} change={change} />
              ))}
            </ul>
          </CollapsibleContent>
          <CollapsibleTrigger
            className={cn(
              "flex w-full items-center gap-3 border-t px-3.5 py-2.5 text-start text-label text-muted-foreground",
              "hover:bg-secondary/50 hover:text-foreground",
              "focus-ring outline-transparent focus-visible:outline-ring",
            )}
          >
            <span aria-hidden className="invisible font-mono text-caption">
              ◆
            </span>
            <span aria-hidden className="font-mono text-caption font-bold">
              ⋯
            </span>
            <span className="group-data-panel-open/collapsible-trigger:hidden">
              {count(rest.length)} more {plural(rest.length, "change")}
            </span>
            <span className="hidden group-data-panel-open/collapsible-trigger:inline">Show fewer changes</span>
          </CollapsibleTrigger>
        </Collapsible>
      )}
    </Card>
  );
}

function ChangeRow({ path, change }: { path: string; change: CompareChange }) {
  const { commit } = change;
  const title = commit.description.split("\n")[0] || "(no description set)";
  return (
    <li>
      <a href={commitHref(path, commit.commitId)} className="flex items-center gap-3 px-3.5 py-2.5 hover:bg-secondary/50">
        <span aria-hidden className="shrink-0 font-mono text-caption text-foreground">
          ◆
        </span>
        <ChangeId id={commit.changeId} prefixLength={commit.changePrefixLen} className="shrink-0" />
        <span className="min-w-0 flex-1 text-label wrap-break-word text-foreground md:truncate">{title}</span>
        {(change.additions !== null || change.deletions !== null) && (
          <span className="shrink-0 font-mono text-caption text-muted-foreground">
            {change.additions !== null && <span className="text-success">+{count(change.additions)}</span>}
            {change.additions !== null && change.deletions !== null && " "}
            {change.deletions !== null && <span className="text-destructive">−{count(change.deletions)}</span>}
          </span>
        )}
      </a>
    </li>
  );
}

function StatsCard({ data, releases }: { data: CompareChanges; releases: boolean }) {
  const rows: [string, string][] = [
    ["Proposals merged", count(data.proposalsMerged)],
    ["Issues closed", count(data.issuesClosed)],
    ["Contributors", data.contributors.join(", ") || "—"],
  ];
  return (
    <Card size="sm">
      <CardTitle>{releases ? "Between these releases" : "Between these revisions"}</CardTitle>
      <dl className="flex flex-col gap-2 text-caption">
        {rows.map(([label, value]) => (
          <div key={label} className="flex items-baseline gap-2">
            <dt className="shrink-0 text-muted-foreground">{label}</dt>
            <dd className="min-w-0 flex-1 text-end font-bold wrap-break-word text-foreground">{value}</dd>
          </div>
        ))}
      </dl>
    </Card>
  );
}

/* A comparison of placeholder changes, measured into the page's skeleton while it loads. */
const SAMPLE_AUTHOR = { name: "Xxxxx Xxxxxx", email: "", timestamp: "2026-01-01T00:00:00Z", tzOffsetMinutes: 0 };
function sampleCommit(index: number) {
  return {
    commitId: index.toString(16).padStart(40, "0"),
    commitPrefixLen: 8,
    changeId: "x".repeat(32),
    changePrefixLen: 4,
    parents: [],
    description: "Xxxxxx xxx xxxxxxxx xxxxx xx xxx xxxx",
    author: SAMPLE_AUTHOR,
    committer: SAMPLE_AUTHOR,
    conflicted: false,
    divergent: false,
    signed: false,
  };
}
const SAMPLE: CompareChanges = {
  opSeq: 0,
  from: sampleCommit(0),
  to: sampleCommit(1),
  fromSigner: null,
  toSigner: null,
  revset: "",
  sections: [0, 1].map((section) => ({
    group: {
      proposalNumber: section + 1,
      proposalTitle: "Xxxxx xxxxx",
      sourceRef: "xxxxxxxx-xxxx",
      mergeOrder: null,
      mergedBy: "xxx",
      mergedAt: null,
    },
    changes: [0, 1, 2].map((row) => ({
      commit: sampleCommit(2 + section * 3 + row),
      additions: 100,
      deletions: 10,
    })),
  })),
  changeCount: 6,
  more: false,
  filesChanged: 10,
  additions: 1000,
  deletions: 100,
  statsTruncated: false,
  proposalsMerged: 2,
  issuesClosed: 1,
  contributors: ["Xxxxx", "Xxxxx"],
};
