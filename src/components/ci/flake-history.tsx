"use client";

import * as React from "react";
import { type FlakeHistoryEntry, flakeHistory } from "$/ci_automation";
import { Badge } from "@/components/ui/badge";
import { Card } from "@/components/ui/card";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { formatSize, shortId } from "@/lib/format";
import { commitRev, projectHref } from "@/lib/project-route";
import { SANDBOX_STATUS } from "@/lib/sandbox-status";

function formatDeltaBytes(delta: number): string {
  const sign = delta > 0 ? "+" : "-";
  return `${sign}${formatSize(Math.abs(delta))}`;
}

/**
 * Hydra/Garnix-style cross-commit trunk history matrix and runtime closure size trendline for
 * the `/flake` page. Hidden automatically until at least 2 trunk runs exist.
 */
export function FlakeHistory({ path }: { path: string }) {
  const [entries, setEntries] = React.useState<FlakeHistoryEntry[]>([]);

  React.useEffect(() => {
    let active = true;
    flakeHistory(path, 12).then(
      (data) => {
        if (active) setEntries(data);
      },
      () => {},
    );
    return () => {
      active = false;
    };
  }, [path]);

  // Display chronologically oldest -> newest left-to-right so regressions read naturally.
  const chronological = React.useMemo(() => [...entries].reverse(), [entries]);

  const outputKeys = React.useMemo(() => {
    const seen = new Set<string>();
    const list: { key: string; label: string }[] = [];
    for (const entry of entries) {
      for (const output of entry.outputs) {
        const key = `${output.kind}/${output.name}`;
        if (seen.has(key)) continue;
        seen.add(key);
        list.push({ key, label: `${output.kind}.${output.name}` });
      }
    }
    return list.sort((a, b) => a.label.localeCompare(b.label)).slice(0, 24);
  }, [entries]);

  const closureSeries = React.useMemo(() => {
    const map = new Map<
      string,
      { attr: string; system: string; points: { commitId: string; size: number; paths: number }[] }
    >();
    for (const entry of chronological) {
      for (const c of entry.closures) {
        const key = `${c.system}/${c.attr}`;
        const existing = map.get(key) ?? { attr: c.attr, system: c.system, points: [] };
        existing.points.push({ commitId: entry.commitId, size: c.totalSize, paths: c.pathCount });
        map.set(key, existing);
      }
    }
    return [...map.values()].filter((s) => s.points.length >= 2);
  }, [chronological]);

  if (entries.length < 2) return null;

  return (
    <Card className="min-w-0 gap-2.5 p-3.5">
      <Tabs defaultValue="matrix" className="min-w-0 gap-2.5">
        <div className="flex flex-wrap items-center gap-2">
          <h2 className="text-label font-bold text-foreground">Trunk history</h2>
          <span className="text-caption text-muted-foreground">last {entries.length} trunk builds</span>
          <div className="flex-1" />
          {closureSeries.length > 0 && (
            <TabsList variant="segmented" size="default">
              <TabsTrigger value="matrix">Outputs</TabsTrigger>
              <TabsTrigger value="closures">Closure sizes</TabsTrigger>
            </TabsList>
          )}
        </div>

        <TabsContent value="matrix">
          <div className="overflow-x-auto rounded-md border">
            <table className="w-full border-collapse text-caption">
              <thead className="bg-secondary text-foreground">
                <tr className="border-b">
                  <th scope="col" className="px-2.5 py-1.5 text-start font-normal">
                    Output (x86_64-linux)
                  </th>
                  {chronological.map((entry) => (
                    <th key={entry.commitId} scope="col" className="px-2 py-1.5 text-center font-mono font-normal">
                      <a
                        href={projectHref(path, "/flake/[...rev]", { rev: [commitRev(entry.commitId)] })}
                        className="inline-flex flex-col items-center gap-0.5 hover:underline"
                        title={`${entry.commitId} (${SANDBOX_STATUS[entry.status].label})`}
                      >
                        <span>{shortId(entry.commitId)}</span>
                        <span
                          className={
                            entry.status === "passed"
                              ? "size-1.5 rounded-full bg-success"
                              : entry.status === "failed" || entry.status === "error" || entry.status === "timed_out"
                                ? "size-1.5 rounded-full bg-destructive"
                                : "size-1.5 rounded-full bg-muted-foreground"
                          }
                        />
                      </a>
                    </th>
                  ))}
                </tr>
              </thead>
              <tbody className="divide-y divide-border">
                {outputKeys.map(({ key, label }) => (
                  <tr key={key} className="hover:bg-secondary/40">
                    <td className="px-2.5 py-1 font-mono text-foreground">{label}</td>
                    {chronological.map((entry) => {
                      const match = entry.outputs.find((o) => `${o.kind}/${o.name}` === key);
                      return (
                        <td key={entry.commitId} className="px-2 py-1 text-center font-mono">
                          {!match ? (
                            <span className="text-muted-foreground">—</span>
                          ) : match.ok ? (
                            <span className="font-bold text-success" title="Evaluated">
                              ✓
                            </span>
                          ) : (
                            <span className="font-bold text-destructive" title="Evaluation error">
                              ✕
                            </span>
                          )}
                        </td>
                      );
                    })}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </TabsContent>

        {closureSeries.length > 0 && (
          <TabsContent value="closures">
            <ul className="flex flex-col gap-2">
              {closureSeries.map((series) => {
                const first = series.points[0]!;
                const last = series.points[series.points.length - 1]!;
                const delta = last.size - first.size;
                const max = Math.max(...series.points.map((p) => p.size), 1);
                return (
                  <li
                    key={`${series.system}/${series.attr}`}
                    className="flex flex-col gap-1.5 rounded-md border bg-card-muted px-3 py-2 text-caption"
                  >
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="font-mono font-bold text-foreground">
                        packages.{series.system}.{series.attr}
                      </span>
                      <span className="font-mono text-muted-foreground">
                        {formatSize(first.size)} → {formatSize(last.size)}
                      </span>
                      {delta !== 0 && (
                        <Badge tone={delta > 0 ? "danger" : "success"} size="sm">
                          {formatDeltaBytes(delta)}
                        </Badge>
                      )}
                    </div>
                    <div className="flex h-8 items-end gap-1">
                      {series.points.map((point) => {
                        const pct = Math.max(12, Math.round((point.size / max) * 100));
                        return (
                          <a
                            key={point.commitId}
                            href={projectHref(path, "/flake/[...rev]", { rev: [commitRev(point.commitId)] })}
                            className="flex h-full flex-1 items-end"
                            title={`${shortId(point.commitId)}: ${formatSize(point.size)} (${point.paths} paths)`}
                          >
                            <div
                              className="w-full rounded-t bg-accent/70 hover:bg-accent"
                              style={{ height: `${pct}%` }}
                            />
                          </a>
                        );
                      })}
                    </div>
                  </li>
                );
              })}
            </ul>
          </TabsContent>
        )}
      </Tabs>
    </Card>
  );
}
