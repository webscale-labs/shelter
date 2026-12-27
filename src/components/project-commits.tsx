import { visitorUser } from "$/auth";
import { commitEffects } from "$/ci_effects";
import { type DiffView as Diff, resolveRevision, revisionDiff } from "$/reads";
import { WithAccount } from "@/components/shell/visiting";
import { LockDiffCards } from "@/components/ci/lock-diff";
import { EmptyState } from "@/components/empty-state";
import { Problem, settle } from "@/components/problem";
import { CommitLine } from "@/components/commit-line";
import { TooComplex } from "@/components/too-complex";
import { Card } from "@/components/ui/card";
import { DiffView } from "@/components/ui/diff-view";
import { toDiffFile } from "@/lib/diff-files";
import { plural, shortId } from "@/lib/format";
import { changeHref, codeHref, commitRev, compareHref } from "@/lib/project-route";

/**
 * One change: `/{owner}/{project}/changes/{rev}` shows the commit `rev` names with its changes
 * against its parents. The log of changes is the Code section's Changes rail.
 */
export async function CommitDiff({ path, rev }: { path: string; rev: string }) {
  // Trunk only decides whether "Compare with trunk" shows; a failed read leaves it out.
  const trunk = resolveRevision(path, "trunk()").catch(() => null);
  const diff = await settle(revisionDiff(path, rev));
  if ("failed" in diff) return <Problem message={diff.failed} />;
  const { commit } = diff;
  const [effects] = (await visitorUser()) === null ? [] : await commitEffects(path, [commit.commitId]);
  const trunkId = (await trunk)?.commit.commitId;
  const body = commit.description.split("\n").slice(1).join("\n").trim();
  // Without the key, files folded in one change would stay folded in its parent.
  return (
    <div key={commit.commitId} className="flex min-w-0 flex-col gap-3">
      <CommitLine commit={commit} effects={effects} />
      {body && (
        <Card size="sm" className="px-4 py-3">
          <p className="whitespace-pre-wrap text-label text-foreground">{body}</p>
        </Card>
      )}
      <div className="flex flex-wrap items-center gap-3 text-caption text-muted-foreground">
        {!diff.tooComplex && (
          <>
            <span>
              {diff.changed} {plural(diff.changed, "file")} changed
            </span>
            <span className="text-success">+{diff.additions}</span>
            <span className="text-destructive">−{diff.deletions}</span>
          </>
        )}
        {commit.parents.map((parent) => (
          <a key={parent} href={changeHref(path, parent)} className="font-mono text-accent">
            parent {shortId(parent)}
          </a>
        ))}
        <a href={codeHref(path, commitRev(commit.commitId))} className="text-accent">
          Browse files
        </a>
        {trunkId && trunkId !== commit.commitId && (
          <WithAccount>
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
          </WithAccount>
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
 * only some of its files, and `empty` when no file changed. A diff that is too complex says so. `changeId` is the change the whole
 * diff belongs to, when there is one.
 */
export function DiffFiles({ diff, changeId, empty }: { diff: Diff; changeId?: string; empty: string }) {
  if (diff.tooComplex) return <TooComplex diff={diff} />;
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
        <EmptyState title="No changes">{empty}</EmptyState>
      ) : (
        <>
          <LockDiffCards diffs={diff.lockDiffs} />
          <DiffView files={diff.files.map((file) => toDiffFile(file, changeId))} />
        </>
      )}
    </>
  );
}
