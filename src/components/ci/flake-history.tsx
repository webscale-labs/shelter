"use client";

import * as React from "react";
import { type FlakeHistoryEntry, flakeHistory } from "$/ci_automation";
import {
  type BisectPredicateKind,
  type BisectRunView,
  cancelBisectRun,
  projectBisectRuns,
  startBisect,
} from "$/ci_bisect";
import { errorMessage } from "@/components/problem";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { formatSize, shortId } from "@/lib/format";
import { commitRev, compareHref, projectHref } from "@/lib/project-route";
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
          <TabsList variant="segmented" size="default">
            <TabsTrigger value="matrix">Outputs</TabsTrigger>
            {closureSeries.length > 0 && <TabsTrigger value="closures">Closure sizes</TabsTrigger>}
            <TabsTrigger value="bisect">Bisect</TabsTrigger>
          </TabsList>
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

        <TabsContent value="bisect">
          <BisectPanel path={path} chronological={chronological} />
        </TabsContent>
      </Tabs>
    </Card>
  );
}

function BisectPanel({
  path,
  chronological,
}: {
  path: string;
  chronological: FlakeHistoryEntry[];
}) {
  const defaultGood = React.useMemo(
    () => chronological.find((e) => e.status === "passed")?.commitId ?? chronological[0]?.commitId ?? "",
    [chronological],
  );
  const defaultBad = React.useMemo(
    () =>
      [...chronological]
        .reverse()
        .find((e) => e.status === "failed" || e.status === "error" || e.status === "timed_out")
        ?.commitId ??
      chronological[chronological.length - 1]?.commitId ??
      "",
    [chronological],
  );

  const [goodRev, setGoodRev] = React.useState(defaultGood);
  const [badRev, setBadRev] = React.useState(defaultBad);
  const [predicateKind, setPredicateKind] = React.useState<BisectPredicateKind>("check");
  const [predicateValue, setPredicateValue] = React.useState("");
  const [runs, setRuns] = React.useState<BisectRunView[]>([]);
  const [starting, setStarting] = React.useState(false);
  const [error, setError] = React.useState<string | null>(null);

  React.useEffect(() => {
    setGoodRev((prev) => prev || defaultGood);
    setBadRev((prev) => prev || defaultBad);
  }, [defaultGood, defaultBad]);

  const refresh = React.useCallback(() => {
    projectBisectRuns(path).then(
      (list) => setRuns(list),
      () => {},
    );
  }, [path]);

  React.useEffect(() => {
    refresh();
  }, [refresh]);

  const hasActive = runs.some((r) => r.status === "queued" || r.status === "running");
  React.useEffect(() => {
    if (!hasActive) return;
    const id = window.setInterval(refresh, 1500);
    return () => window.clearInterval(id);
  }, [hasActive, refresh]);

  const handleStart = (e: React.FormEvent) => {
    e.preventDefault();
    if (!goodRev.trim() || !badRev.trim()) return;
    setStarting(true);
    setError(null);
    startBisect(path, {
      goodRev: goodRev.trim(),
      badRev: badRev.trim(),
      predicateKind,
      predicateValue: predicateValue.trim(),
      maxSteps: 12,
    }).then(
      (run) => {
        setRuns((prev) => [run, ...prev.filter((r) => r.id !== run.id)]);
        setStarting(false);
      },
      (err: unknown) => {
        setError(errorMessage(err));
        setStarting(false);
      },
    );
  };

  return (
    <div className="flex flex-col gap-3">
      <form onSubmit={handleStart} className="grid gap-2 rounded-md border bg-card-muted p-3 text-caption sm:grid-cols-2">
        <label className="flex flex-col gap-1 text-muted-foreground">
          <span>Known good revision</span>
          <input
            type="text"
            value={goodRev}
            onChange={(e) => setGoodRev(e.target.value)}
            placeholder="commit ID or revset"
            className="h-7 rounded border border-input bg-background px-2 font-mono text-caption text-foreground"
          />
        </label>
        <label className="flex flex-col gap-1 text-muted-foreground">
          <span>Known bad revision</span>
          <input
            type="text"
            value={badRev}
            onChange={(e) => setBadRev(e.target.value)}
            placeholder="trunk() or commit ID"
            className="h-7 rounded border border-input bg-background px-2 font-mono text-caption text-foreground"
          />
        </label>
        <label className="flex flex-col gap-1 text-muted-foreground">
          <span>Condition</span>
          <select
            value={predicateKind}
            onChange={(e) => setPredicateKind(e.target.value as BisectPredicateKind)}
            className="h-7 rounded border border-input bg-background px-2 text-caption text-foreground"
          >
            <option value="check">Check failure (optional output name)</option>
            <option value="closure_delta">Closure growth exceeds MiB</option>
            <option value="no_cve">Introduced CVE ID</option>
          </select>
        </label>
        <label className="flex flex-col gap-1 text-muted-foreground">
          <span>
            {predicateKind === "closure_delta"
              ? "Max growth (MiB)"
              : predicateKind === "no_cve"
                ? "CVE ID (or blank for any)"
                : "Check / output name (optional)"}
          </span>
          <input
            type="text"
            value={predicateValue}
            onChange={(e) => setPredicateValue(e.target.value)}
            placeholder={
              predicateKind === "closure_delta"
                ? "10"
                : predicateKind === "no_cve"
                  ? "CVE-2025-..."
                  : "default"
            }
            className="h-7 rounded border border-input bg-background px-2 font-mono text-caption text-foreground"
          />
        </label>
        <div className="flex flex-wrap items-center gap-2 sm:col-span-2">
          <Button type="submit" size="sm" disabled={starting}>
            {starting ? "Starting bisect…" : "Find offending commit"}
          </Button>
          {error && <span className="text-danger">{error}</span>}
        </div>
      </form>

      {runs.length > 0 && (
        <ul className="flex flex-col gap-2">
          {runs.map((run) => (
            <li key={run.id} className="flex flex-col gap-1.5 rounded-md border bg-card p-2.5 text-caption">
              <div className="flex flex-wrap items-center gap-2">
                <span className="font-mono font-bold text-foreground">Bisect #{run.id}</span>
                <Badge
                  tone={
                    run.status === "found"
                      ? "success"
                      : run.status === "failed" || run.status === "cancelled"
                        ? "danger"
                        : "accent"
                  }
                  size="sm"
                >
                  {run.status}
                </Badge>
                <span className="font-mono text-muted-foreground">
                  {shortId(run.goodCommit)}..{shortId(run.badCommit)} ({run.totalCommits} commits)
                </span>
                <div className="flex-1" />
                {(run.status === "queued" || run.status === "running") && (
                  <Button
                    type="button"
                    size="sm"
                    variant="secondary"
                    onClick={() => void cancelBisectRun(path, run.id).then(refresh, () => {})}
                  >
                    Cancel
                  </Button>
                )}
              </div>
              {run.summary && <p className="text-foreground">{run.summary}</p>}
              {run.culpritCommit && run.culpritParent && (
                <p className="flex flex-wrap items-center gap-2 font-mono">
                  <span className="text-muted-foreground">Culprit:</span>
                  <a
                    href={projectHref(path, "/flake/[...rev]", { rev: [commitRev(run.culpritCommit)] })}
                    className="font-semibold text-foreground hover:underline"
                  >
                    {shortId(run.culpritCommit)}
                  </a>
                  <a
                    href={compareHref(path, {
                      from: shortId(run.culpritParent),
                      to: shortId(run.culpritCommit),
                      fromId: run.culpritParent,
                      toId: run.culpritCommit,
                    })}
                    className="text-accent hover:underline"
                  >
                    Compare with parent →
                  </a>
                </p>
              )}
              {run.steps.length > 0 && (
                <details className="text-[11px] text-muted-foreground">
                  <summary className="cursor-pointer hover:text-foreground">
                    {run.steps.length} probe step{run.steps.length === 1 ? "" : "s"}
                  </summary>
                  <ul className="mt-1 flex flex-col gap-0.5 font-mono">
                    {run.steps.map((s) => (
                      <li key={s.step}>
                        #{s.step} {shortId(s.commitId)} →{" "}
                        <span className={s.outcome === "bad" ? "text-destructive" : s.outcome === "good" ? "text-success" : ""}>
                          {s.outcome}
                        </span>
                        {s.reusedCache ? " [cached]" : ""} · {s.detail}
                      </li>
                    ))}
                  </ul>
                </details>
              )}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}
