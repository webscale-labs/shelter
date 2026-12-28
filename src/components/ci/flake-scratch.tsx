"use client";

import { projectScratchRuns } from "$/ci_scratch";
import { ScratchStatus } from "@/components/ci/scratch-workbench";
import { useLoad } from "@/components/requests";
import { Time } from "@/components/time";
import { Card } from "@/components/ui/card";
import { shortId } from "@/lib/format";
import { scratchHref } from "@/lib/project-route";

/**
 * Compact Flake sidebar card linking the signed-in user to their active scratch runs.
 * Renders nothing when the user has none.
 */
export function FlakeScratchCard({ path }: { path: string }) {
  const { data: runs = [], error } = useLoad(() => projectScratchRuns(path, 5), [path]);
  if (runs.length === 0 && error === null) return null;

  return (
    <Card className="min-w-0 gap-2">
      <div className="flex items-center gap-1.5">
        <h2 className="text-label font-bold text-foreground">Your scratch runs</h2>
        {error === null && <span className="text-caption text-muted-foreground">({runs.length})</span>}
      </div>
      {error !== null && <p className="text-caption text-destructive">{error}</p>}
      <ul className="divide-y divide-border">
        {runs.map((run) => (
          <li key={run.id} className="flex items-center gap-2 py-1.5 text-caption first:pt-0 last:pb-0">
            <a
              href={scratchHref(path, run.id)}
              className="font-mono text-accent hover:text-accent-hover hover:underline"
            >
              #{run.id} ({shortId(run.commitId)})
            </a>
            <ScratchStatus status={run.status} />
            <span className="ms-auto text-muted-foreground">
              <Time value={run.createdAt} format="narrow" />
            </span>
          </li>
        ))}
      </ul>
    </Card>
  );
}
