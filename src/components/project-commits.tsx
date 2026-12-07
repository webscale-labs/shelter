import { type DiffView as Diff, resolveRevision, revisionDiff } from "$/reads";
import { Problem, errorMessage } from "@/components/problem";
import { CommitLine } from "@/components/commit-line";
import { Card } from "@/components/ui/card";
import { DiffView } from "@/components/ui/diff-view";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { toDiffFile } from "@/lib/diff-files";
import { plural, shortId } from "@/lib/format";
import { changeHref, codeHref, commitRev, compareHref } from "@/lib/project-route";

/**
 * One change: `/{owner}/{project}/changes/{rev}` shows the commit `rev` names with its changes
 * against its parents. The log of changes is the Code section's Changes rail.
 */
export async function CommitDiff({ path, rev }: { path: string; rev: string }) {
  let diff: Diff;
  // Trunk only decides whether "Compare with trunk" shows; a failed read leaves it out.
  const trunk = resolveRevision(path, "trunk()").catch(() => null);
  try {
    diff = await revisionDiff(path, rev);
  } catch (error) {
    return <Problem message={errorMessage(error)} />;
  }
  const { commit } = diff;
  const trunkId = (await trunk)?.commit.commitId;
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
          {diff.changed} {plural(diff.changed, "file")} changed
        </span>
        <span className="text-success">+{diff.additions}</span>
        <span className="text-destructive">−{diff.deletions}</span>
        {commit.parents.map((parent) => (
          <a key={parent} href={changeHref(path, parent)} className="font-mono text-accent">
            parent {shortId(parent)}
          </a>
        ))}
        <a href={codeHref(path, commitRev(commit.commitId))} className="text-accent">
          Browse files
        </a>
        {trunkId && trunkId !== commit.commitId && (
          <a
            href={compareHref(path, {
              from: commit.commitId.slice(0, Math.max(12, commit.commitPrefixLen)),
              fromId: commit.commitId,
              to: "trunk()",
              toId: trunkId,
            })}
            className="text-accent"
          >
            Compare with trunk
          </a>
        )}
      </div>
      <DiffFiles
        diff={diff}
        changeId={commit.changeId}
        empty="This commit has the same files as the merge of its parents."
      />
    </div>
  );
}

/**
 * The changed files of `diff` in a `DiffView`, with a note when the diff stopped early or lists
 * only some of its files, and `empty` when no file changed. `changeId` is the change the whole
 * diff belongs to, when there is one.
 */
export function DiffFiles({ diff, changeId, empty }: { diff: Diff; changeId?: string; empty: string }) {
  return (
    <>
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
            <EmptyDescription>{empty}</EmptyDescription>
          </EmptyHeader>
        </Empty>
      ) : (
        <DiffView files={diff.files.map((file) => toDiffFile(file, changeId))} />
      )}
    </>
  );
}
