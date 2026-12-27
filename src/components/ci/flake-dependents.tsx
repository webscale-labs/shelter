"use client";

import * as React from "react";
import {
  type DownstreamDryRunResult,
  type ProjectDependentsView,
  projectDependents,
  runDownstreamDryRun,
} from "$/nix_ecosystem";
import { errorMessage } from "@/components/problem";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { plural, shortId } from "@/lib/format";
import { commitRev, projectHref } from "@/lib/project-route";

/**
 * Reverse-dependency ("Used by") card on the Flake page listing visible downstream Shelter
 * projects that pin this repository in their trunk lockfile, with optional downstream scratch
 * dry-run triggers.
 */
export function FlakeDependentsCard({ path, rev }: { path: string; rev: string | null }) {
  const [data, setData] = React.useState<ProjectDependentsView | null>(null);
  const [runningPath, setRunningPath] = React.useState<string | null>(null);
  const [results, setResults] = React.useState<Record<string, DownstreamDryRunResult>>({});
  const [error, setError] = React.useState<string | null>(null);

  React.useEffect(() => {
    let active = true;
    projectDependents(path).then(
      (res) => {
        if (active) setData(res);
      },
      () => {},
    );
    return () => {
      active = false;
    };
  }, [path]);

  if (!data || data.dependents.length === 0) return null;

  const handleDryRun = (dependentPath: string) => {
    setRunningPath(dependentPath);
    setError(null);
    runDownstreamDryRun(path, dependentPath, rev).then(
      (res) => {
        setResults((prev) => ({ ...prev, [dependentPath]: res }));
        setRunningPath(null);
      },
      (err: unknown) => {
        setError(errorMessage(err));
        setRunningPath(null);
      },
    );
  };

  return (
    <Card className="min-w-0 gap-2.5 p-3.5">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="text-label font-bold text-foreground">Used by</h2>
        <span className="text-caption text-muted-foreground">
          {data.dependents.length} downstream {plural(data.dependents.length, "project")}
        </span>
      </div>

      {error && <p className="text-caption text-danger">{error}</p>}

      <ul className="flex flex-col divide-y divide-border rounded-md border">
        {data.dependents.map((dep) => {
          const dryRun = results[dep.projectPath];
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
                {dryRun && (
                  <a
                    href={projectHref(dryRun.dependentPath, "/scratch/[id]", { id: String(dryRun.scratchRunId) })}
                    className="font-mono text-accent hover:underline"
                  >
                    Scratch #{dryRun.scratchRunId} →
                  </a>
                )}
                {dep.canDryRun && (
                  <Button
                    type="button"
                    size="sm"
                    variant="secondary"
                    disabled={runningPath !== null}
                    onClick={() => handleDryRun(dep.projectPath)}
                  >
                    {runningPath === dep.projectPath
                      ? "Queueing…"
                      : rev && rev !== "trunk()"
                        ? `Dry-run against ${shortId(rev)}`
                        : "Dry-run against trunk"}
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
