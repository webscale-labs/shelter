import { type CommitSummary, type DiffFile, type DiffView as Diff, type LogPage, projectLog, revisionDiff } from "$/reads";
import { CommitLine } from "@/components/project-files";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { ChangeId } from "@/components/ui/change-id";
import { DiffView } from "@/components/ui/diff-view";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { Input } from "@/components/ui/input";
import { SkeletonSuspense } from "@/components/ui/skeleton";
import { toConflictFile } from "@/lib/conflicts";
import { commitRev, projectHref } from "@/lib/project-route";

const PAGE_ROWS = 50;

/* A full page of placeholder commits, measured into the list's skeleton while the log loads. */
const SAMPLE_AUTHOR = { name: "Xxxxx Xxxxxx", email: "", timestamp: "2026-01-01T00:00:00Z", tzOffsetMinutes: 0 };
const SAMPLE_PAGE: Pick<LogPage, "revset" | "commits" | "more"> = {
  revset: "",
  more: true,
  commits: Array.from({ length: PAGE_ROWS }, (_, i) => ({
    commitId: i.toString(16).padStart(40, "0"),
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
  })),
};

/**
 * The Commits section: `/{owner}/{project}/commits` lists the commits of a revset (`?revset=`,
 * every visible commit by default) a page at a time (`?offset=`), and
 * `/{owner}/{project}/commits/{rev}` shows one commit with its changes against its parents.
 */
export function ProjectCommits({
  path,
  segments,
  searchParams,
}: {
  path: string;
  segments: string[];
  searchParams: { get(name: string): string | null };
}) {
  if (segments.length > 0) return <CommitDiff path={path} rev={segments.join("/")} />;
  const revset = searchParams.get("revset") ?? "";
  const offset = Math.max(0, Number.parseInt(searchParams.get("offset") ?? "0", 10) || 0);
  return (
    <div className="flex min-w-0 flex-col gap-3">
      <RevsetForm path={path} revset={revset} />
      {/*
       * A new boundary for each page of each revset, so moving to one shows a skeleton of a
       * sample page at once, instead of keeping the old page up while the log loads.
       */}
      <SkeletonSuspense
        key={`${path}\n${revset}\n${offset}`}
        label="Loading commits"
        skeleton={<CommitLog path={path} revset={revset} offset={offset} page={SAMPLE_PAGE} />}
      >
        <LoadedCommitLog path={path} revset={revset} offset={offset} />
      </SkeletonSuspense>
    </div>
  );
}

async function LoadedCommitLog({ path, revset, offset }: { path: string; revset: string; offset: number }) {
  let page: LogPage;
  try {
    page = await projectLog(path, revset || null, offset, PAGE_ROWS);
  } catch (error) {
    return <Problem error={error} />;
  }
  return <CommitLog path={path} revset={revset} offset={offset} page={page} />;
}

function CommitLog({
  path,
  revset,
  offset,
  page,
}: {
  path: string;
  revset: string;
  offset: number;
  page: Pick<LogPage, "revset" | "commits" | "more">;
}) {
  const pageHref = (next: number) => {
    const search = new URLSearchParams();
    if (revset) search.set("revset", revset);
    if (next > 0) search.set("offset", String(next));
    const query = search.toString();
    return query ? `${projectHref(path, "commits")}?${query}` : projectHref(path, "commits");
  };
  return (
    <div className="flex min-w-0 flex-col gap-3">
      {page.commits.length === 0 ? (
        <Empty className="border border-dashed border-border bg-card">
          <EmptyHeader>
            <EmptyTitle>No commits</EmptyTitle>
            <EmptyDescription>
              The revset <span className="font-mono">{page.revset}</span> has no commits here.
            </EmptyDescription>
          </EmptyHeader>
        </Empty>
      ) : (
        <Card size="sm" className="gap-0 p-0">
          <ul className="divide-y divide-border">
            {page.commits.map((commit) => (
              <CommitRow key={commit.commitId} path={path} commit={commit} />
            ))}
          </ul>
        </Card>
      )}
      <div className="flex items-center gap-2">
        {offset > 0 && (
          <Button variant="secondary" size="sm" render={<a href={pageHref(Math.max(0, offset - PAGE_ROWS))} />}>
            Newer
          </Button>
        )}
        {page.more && (
          <Button variant="secondary" size="sm" render={<a href={pageHref(offset + page.commits.length)} />}>
            Older
          </Button>
        )}
      </div>
    </div>
  );
}

function RevsetForm({ path, revset }: { path: string; revset: string }) {
  return (
    <form method="get" action={projectHref(path, "commits")} className="flex items-center gap-2">
      <Input
        name="revset"
        defaultValue={revset}
        placeholder="all()"
        aria-label="Revset"
        className="max-w-md font-mono"
      />
      <Button type="submit" variant="secondary" size="sm">
        Show
      </Button>
    </form>
  );
}

function CommitRow({ path, commit }: { path: string; commit: CommitSummary }) {
  const title = commit.description.split("\n")[0] || "(no description set)";
  return (
    <li>
      <a
        href={projectHref(path, "commits", commitRev(commit.commitId))}
        className="flex items-center gap-3 px-3 py-2 text-caption hover:bg-secondary/50"
      >
        <ChangeId id={commit.changeId} prefixLength={commit.changePrefixLen} className="shrink-0" />
        <span className="shrink-0 font-mono text-muted-foreground">
          {commit.commitId.slice(0, Math.max(8, commit.commitPrefixLen))}
        </span>
        <span className="min-w-0 flex-1 truncate text-label text-foreground">{title}</span>
        {commit.conflicted && (
          <Badge tone="warning" size="sm">
            Conflict
          </Badge>
        )}
        {commit.divergent && (
          <Badge tone="danger" size="sm">
            Divergent
          </Badge>
        )}
        <span className="shrink-0 text-muted-foreground">{commit.author.name || commit.author.email}</span>
        <time dateTime={commit.author.timestamp} className="shrink-0 text-muted-foreground" suppressHydrationWarning>
          {new Date(commit.author.timestamp).toLocaleDateString()}
        </time>
      </a>
    </li>
  );
}

async function CommitDiff({ path, rev }: { path: string; rev: string }) {
  let diff: Diff;
  try {
    diff = await revisionDiff(path, rev);
  } catch (error) {
    return <Problem error={error} />;
  }
  const { commit } = diff;
  const body = commit.description.split("\n").slice(1).join("\n").trim();
  return (
    <div className="flex min-w-0 flex-col gap-3">
      <CommitLine commit={commit} />
      {body && (
        <Card size="sm" className="px-4 py-3">
          <p className="whitespace-pre-wrap text-label text-foreground">{body}</p>
        </Card>
      )}
      <div className="flex flex-wrap items-center gap-3 text-caption text-muted-foreground">
        <span>
          {diff.changed} {diff.changed === 1 ? "file" : "files"} changed
        </span>
        <span className="text-success">+{diff.additions}</span>
        <span className="text-destructive">−{diff.deletions}</span>
        {commit.parents.map((parent) => (
          <a key={parent} href={projectHref(path, "commits", commitRev(parent))} className="font-mono text-accent">
            parent {parent.slice(0, 8)}
          </a>
        ))}
        <a href={projectHref(path, "files", commitRev(commit.commitId))} className="text-accent">
          Browse files
        </a>
      </div>
      {diff.truncated ? (
        <p className="text-caption text-muted-foreground">
          This diff took too long to finish, so it stops after {diff.changed} changed paths.
        </p>
      ) : (
        diff.files.length < diff.changed && (
          <p className="text-caption text-muted-foreground">
            Showing the first {diff.files.length} changed files.
          </p>
        )
      )}
      {diff.files.length === 0 ? (
        <Empty className="border border-dashed border-border bg-card">
          <EmptyHeader>
            <EmptyTitle>No changes</EmptyTitle>
            <EmptyDescription>This commit has the same files as the merge of its parents.</EmptyDescription>
          </EmptyHeader>
        </Empty>
      ) : (
        <DiffView files={diff.files.map((file) => diffFile(file, commit.changeId))} />
      )}
    </div>
  );
}

/**
 * A changed file for `DiffView`. A patch too large to send, or a side too large to read, shows as
 * a file without hunks; a conflicted file with its conflict's regions renders ConflictView
 * instead of its patch.
 */
function diffFile(file: DiffFile, changeId: string) {
  return {
    path: file.path,
    status: file.binary ? ("binary" as const) : file.change,
    patch: file.patch ?? undefined,
    meta: file.patchTooLarge || file.tooLarge ? "Too large to show" : file.conflicted ? "Conflicted" : undefined,
    changeId,
    conflict: file.conflict ? toConflictFile(file.conflict) : undefined,
  };
}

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
