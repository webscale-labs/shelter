"use client";

import * as React from "react";
import { type DownstreamDryRunResult, projectDependents, runDownstreamDryRun } from "$/nix_ecosystem";
import { useLoad, useTask } from "@/components/requests";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { plural, shortId } from "@/lib/format";
import { commitRev, projectHref, scratchHref } from "@/lib/project-route";

/** What a dry run pins: the commit of `rev`, a hex ID or a revset, or trunk. */
function targetLabel(rev: string | null): string {
  if (!rev || rev === "trunk()") return "trunk";
  const commit = /^(?:commit_id\()?([0-9a-f]{8,})\)?$/.exec(rev)?.[1];
  return commit ? shortId(commit) : rev;
}

/**
 * The projects that pin this one in the lockfile on their trunk ("Used by"), as far as the viewer
 * can see them, and dry runs of their checks with the commit `rev` of this project. Give it a `key`
 * of both, as its state belongs to them.
 */
export function FlakeDependentsCard({ path, rev }: { path: string; rev: string | null }) {
  const { data, error: loadError } = useLoad(() => projectDependents(path), [path]);
  const { busy, running, error, run } = useTask();
  const [results, setResults] = React.useState<Record<string, DownstreamDryRunResult>>({});

  if (!data) {
    return loadError && (
      <Card className="min-w-0 gap-2.5 p-3.5">
        <h2 className="text-label font-bold text-foreground">Used by</h2>
        <p role="alert" className="text-caption text-destructive">The dependents could not be loaded: {loadError}</p>
      </Card>
    );
  }
  if (data.dependents.length === 0) return null;

  const dryRun = (dependent: string) =>
    run(async () => {
      const result = await runDownstreamDryRun(path, dependent, rev);
      setResults((all) => ({ ...all, [dependent]: result }));
    }, dependent);

  return (
    <Card className="min-w-0 gap-2.5 p-3.5">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="text-label font-bold text-foreground">Used by</h2>
        <span className="text-caption text-muted-foreground">
          {data.more
            ? `the first ${data.dependents.length} downstream projects`
            : `${data.dependents.length} downstream ${plural(data.dependents.length, "project")}`}
        </span>
      </div>

      {error && <p role="alert" className="text-caption text-destructive">{error}</p>}

      <ul className="flex flex-col divide-y divide-border rounded-md border">
        {data.dependents.map((dep) => {
          const result = results[dep.projectPath];
          return (
            <li
              key={`${dep.projectPath}:${dep.inputName}`}
              className="flex flex-wrap items-center justify-between gap-2 px-3 py-2 text-caption"
            >
              <div className="flex min-w-0 flex-col gap-0.5">
                <div className="flex flex-wrap items-center gap-1.5">
                  <a
                    href={projectHref(dep.projectPath, "/flake")}
                    className="font-mono font-semibold text-foreground hover:underline"
                  >
                    {dep.projectPath}
                  </a>
                  <span className="font-mono text-muted-foreground">inputs.{dep.inputName}</span>
                  {dep.upToDate ? (
                    <Badge tone="success" size="sm">
                      up to date
                    </Badge>
                  ) : dep.commitsBehind !== null ? (
                    <Badge tone="warning" size="sm">
                      {dep.commitsBehind}
                      {dep.behindMore ? "+" : ""} {plural(dep.commitsBehind, "commit")} behind
                    </Badge>
                  ) : (
                    <Badge tone="outline" size="sm">
                      pinned
                    </Badge>
                  )}
                </div>
                <span className="font-mono text-[11px] text-muted-foreground">
                  pins{" "}
                  <a
                    href={projectHref(path, "/flake/[...rev]", { rev: [commitRev(dep.pinnedCommitId)] })}
                    className="hover:text-foreground hover:underline"
                  >
                    {shortId(dep.pinnedCommitId)}
                  </a>
                </span>
              </div>

              <div className="flex shrink-0 items-center gap-2">
                {result && (
                  <a
                    href={scratchHref(result.dependentPath, result.scratchRunId)}
                    className="font-mono text-accent hover:underline"
                  >
                    Scratch #{result.scratchRunId} →
                  </a>
                )}
                {dep.canDryRun && (
                  <Button
                    type="button"
                    size="sm"
                    variant="secondary"
                    disabled={busy}
                    onClick={() => void dryRun(dep.projectPath)}
                  >
                    {running.has(dep.projectPath) ? "Queueing…" : `Dry-run against ${targetLabel(rev)}`}
                  </Button>
                )}
              </div>
            </li>
          );
        })}
      </ul>
    </Card>
  );
}
