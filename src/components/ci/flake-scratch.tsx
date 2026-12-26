"use client";

import * as React from "react";
import { type ScratchRunView, projectScratchRuns } from "$/ci_scratch";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Card } from "@/components/ui/card";
import { shortId } from "@/lib/format";
import { scratchHref } from "@/lib/project-route";

function toneOf(status: string): "success" | "warning" | "danger" | "outline" | "neutral" {
  switch (status) {
    case "passed":
      return "success";
    case "running":
    case "queued":
      return "warning";
    case "failed":
    case "timed_out":
    case "error":
      return "danger";
    case "superseded":
      return "outline";
    default:
      return "neutral";
  }
}

/**
 * Compact Flake sidebar card linking the signed-in user to their active scratch runs.
 * Renders nothing for anonymous visitors or when the user has no active scratch runs.
 */
export function FlakeScratchCard({ path }: { path: string }) {
  const [runs, setRuns] = React.useState<ScratchRunView[] | null>(null);

  React.useEffect(() => {
    let active = true;
    projectScratchRuns(path, 5).then(
      (data) => {
        if (active) setRuns(data);
      },
      () => {
        if (active) setRuns(null);
      },
    );
    return () => {
      active = false;
    };
  }, [path]);

  if (!runs || runs.length === 0) return null;

  return (
    <Card className="min-w-0 gap-2">
      <div className="flex items-center gap-1.5">
        <h2 className="text-label font-bold text-foreground">Your scratch runs</h2>
        <span className="text-caption text-muted-foreground">({runs.length})</span>
      </div>
      <ul className="divide-y divide-border">
        {runs.map((run) => (
          <li key={run.id} className="flex items-center gap-2 py-1.5 text-caption first:pt-0 last:pb-0">
            <a
              href={scratchHref(path, run.id)}
              className="font-mono text-accent hover:text-accent-hover hover:underline"
            >
              #{run.id} ({shortId(run.commitId)})
            </a>
            <Badge tone={toneOf(run.status)} size="sm">
              {run.status}
            </Badge>
            <span className="ms-auto text-muted-foreground">
              <Time value={run.createdAt} format="narrow" />
            </span>
          </li>
        ))}
      </ul>
    </Card>
  );
}
