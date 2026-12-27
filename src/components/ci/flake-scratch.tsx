"use client";

import * as React from "react";
import { type ScratchRunView, projectScratchRuns } from "$/ci_scratch";
import { ScratchStatus } from "@/components/ci/scratch-workbench";
import { errorMessage } from "@/components/problem";
import { Time } from "@/components/time";
import { Card } from "@/components/ui/card";
import { shortId } from "@/lib/format";
import { scratchHref } from "@/lib/project-route";

/**
 * Compact Flake sidebar card linking the signed-in user to their active scratch runs.
 * Renders nothing when the user has none.
 */
export function FlakeScratchCard({ path }: { path: string }) {
  const [read, setRead] = React.useState<{ path: string; runs: ScratchRunView[]; error: string | null } | null>(null);

  React.useEffect(() => {
    let active = true;
    projectScratchRuns(path, 5).then(
      (runs) => {
        if (active) setRead({ path, runs, error: null });
      },
      (error) => {
        if (active) setRead({ path, runs: [], error: errorMessage(error) });
      },
    );
    return () => {
      active = false;
    };
  }, [path]);

  // The runs of another project stay until this one's are here.
  if (read === null || read.path !== path) return null;
  if (read.runs.length === 0 && read.error === null) return null;

  return (
    <Card className="min-w-0 gap-2">
      <div className="flex items-center gap-1.5">
        <h2 className="text-label font-bold text-foreground">Your scratch runs</h2>
        {read.error === null && <span className="text-caption text-muted-foreground">({read.runs.length})</span>}
      </div>
      {read.error !== null && <p className="text-caption text-destructive">{read.error}</p>}
      <ul className="divide-y divide-border">
        {read.runs.map((run) => (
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
