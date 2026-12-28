"use client";

import * as React from "react";
import { type FlakeHistoryEntry, flakeHistory } from "$/ci_evaluations";
import {
  type BisectPredicateKind,
  type BisectRunView,
  cancelBisectRun,
  getBisectRun,
  projectBisectRuns,
  startBisect,
} from "$/ci_bisect";
import { ClosureDiffView } from "@/components/ci/closure-diff";
import { DrvDiffView } from "@/components/ci/drv-diff";
import { useLoad, useTask } from "@/components/requests";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { formatSize, formatSizeDelta, plural, shortId } from "@/lib/format";
import { outputPath } from "@/lib/flake";
import { commitRev, compareHref, projectHref } from "@/lib/project-route";
import { SANDBOX_STATUS } from "@/lib/sandbox-status";

/** Rows of the matrix before "Show more". */
const OUTPUTS_SHOWN = 24;

/** Which outputs the last trunk commits had, how their closures grew, and a bisect between two of them. */
export function FlakeHistory({ path }: { path: string }) {
  const { data: entries = [] } = useLoad(() => flakeHistory(path, 12), [path]);
  const [allOutputs, setAllOutputs] = React.useState(false);

  // The oldest is on the left.
  const chronological = React.useMemo(() => [...entries].reverse(), [entries]);

  const outputLabels = React.useMemo(() => {
    const labels = new Set(entries.flatMap((entry) => entry.outputs.map((output) => `${output.kind}.${output.name}`)));
    return [...labels].sort((a, b) => a.localeCompare(b));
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
                {(allOutputs ? outputLabels : outputLabels.slice(0, OUTPUTS_SHOWN)).map((label) => (
                  <tr key={label} className="hover:bg-secondary/40">
                    <td className="px-2.5 py-1 font-mono text-foreground">{label}</td>
                    {chronological.map((entry) => {
                      const match = entry.outputs.find((output) => `${output.kind}.${output.name}` === label);
                      return (
                        <td key={entry.commitId} className="px-2 py-1 text-center font-mono">
                          {entry.outputHidden ? (
                            <span className="text-muted-foreground" title="Built from an input that you can't read">
                              hidden
                            </span>
                          ) : !match ? (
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
          {outputLabels.length > OUTPUTS_SHOWN && (
            <Button
              type="button"
              size="sm"
              variant="ghost"
              className="mt-1.5"
              aria-expanded={allOutputs}
              onClick={() => setAllOutputs((all) => !all)}
            >
              {allOutputs ? `Show the first ${OUTPUTS_SHOWN} outputs` : `Show ${outputLabels.length - OUTPUTS_SHOWN} more ${plural(outputLabels.length - OUTPUTS_SHOWN, "output")}`}
            </Button>
          )}
          <p className="mt-1.5 text-caption text-muted-foreground">
            ✓ means that the output evaluates. The dot of a commit says how its build and checks ended.
          </p>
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
                          {formatSizeDelta(delta)}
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

const FAILED = ["failed", "error", "timed_out"];

/** While a bisect waits or runs, how often to look for its next step. */
const POLL_MS = 1_500;

/** The newest failed build that came after a passed one, and the last one that passed before it. */
function defaultRange(chronological: FlakeHistoryEntry[]): { good: string; bad: string } {
  const passed = (entry: FlakeHistoryEntry) => entry.status === "passed";
  const first = chronological.findIndex(passed);
  const bad = chronological.filter((entry, index) => index > first && FAILED.includes(entry.status)).at(-1);
  if (first < 0 || bad === undefined) {
    return { good: chronological[Math.max(first, 0)]?.commitId ?? "", bad: chronological.at(-1)?.commitId ?? "" };
  }
  const good = chronological.slice(0, chronological.indexOf(bad)).filter(passed).at(-1);
  return { good: good?.commitId ?? "", bad: bad.commitId };
}

function BisectPanel({
  path,
  chronological,
}: {
  path: string;
  chronological: FlakeHistoryEntry[];
}) {
  const [{ good, bad }, setRange] = React.useState(() => defaultRange(chronological));
  const [predicateKind, setPredicateKind] = React.useState<BisectPredicateKind>("check");
  const [predicateValue, setPredicateValue] = React.useState("");
  const { data: runs = [], error: loadError, reload, setData: setRuns } = useLoad(
    () => projectBisectRuns(path),
    [path],
    {
      pollMs: (all) => (all.some(({ status }) => status === "queued" || status === "running") ? POLL_MS : null),
    },
  );
  const { running, error: taskError, run: runTask } = useTask();
  const starting = running.has("start");
  const error = taskError ?? loadError;

  const start = (event: React.FormEvent) => {
    event.preventDefault();
    if (!good.trim() || !bad.trim()) return;
    void runTask(async () => {
      const started = await startBisect(path, {
        goodRev: good.trim(),
        badRev: bad.trim(),
        predicateKind,
        predicateValue: predicateValue.trim(),
        maxSteps: 12,
        system: null,
      });
      setRuns([started, ...runs.filter((run) => run.id !== started.id)]);
      reload();
    }, "start");
  };

  return (
    <div className="flex flex-col gap-3">
      <form onSubmit={start} className="grid gap-2 rounded-md border bg-card-muted p-3 text-caption sm:grid-cols-2">
        <label className="flex flex-col gap-1 text-muted-foreground">
          <span>Known good revision</span>
          <input
            type="text"
            value={good}
            onChange={(event) => setRange({ good: event.target.value, bad })}
            placeholder="commit ID or revset"
            className="h-7 rounded border border-input bg-background px-2 font-mono text-caption text-foreground"
          />
        </label>
        <label className="flex flex-col gap-1 text-muted-foreground">
          <span>Known bad revision</span>
          <input
            type="text"
            value={bad}
            onChange={(event) => setRange({ good, bad: event.target.value })}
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
            <option value="check">A check or package fails</option>
            <option value="closure_delta">A package&apos;s closure grows</option>
            <option value="no_cve">A CVE comes in</option>
          </select>
        </label>
        <label className="flex flex-col gap-1 text-muted-foreground">
          <span>
            {predicateKind === "closure_delta"
              ? "Max growth (MiB)"
              : predicateKind === "no_cve"
                ? "CVE ID (blank: any that the good revision lacks)"
                : "Check or package (blank: all)"}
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
                  : "checks.unit"
            }
            className="h-7 rounded border border-input bg-background px-2 font-mono text-caption text-foreground"
          />
        </label>
        <div className="flex flex-wrap items-center gap-2 sm:col-span-2">
          <Button type="submit" size="sm" disabled={starting}>
            {starting ? "Starting bisect…" : "Find offending commit"}
          </Button>
          {error && <span className="text-destructive">{error}</span>}
        </div>
      </form>

      {runs.length > 0 && (
        <ul className="flex flex-col gap-2">
          {runs.map((run) => (
            <BisectRun
              key={run.id}
              path={path}
              run={run}
              onCancel={() => void runTask(async () => {
                await cancelBisectRun(path, run.id);
                reload();
              }, "cancel")}
            />
          ))}
        </ul>
      )}
    </div>
  );
}

/** How a run ended, and what its badge says; `found` is the only success. */
const RUN_STATUS: Record<string, { label: string; tone: "success" | "danger" | "warning" | "neutral" | "accent" }> = {
  queued: { label: "queued", tone: "accent" },
  running: { label: "running", tone: "accent" },
  found: { label: "found", tone: "success" },
  not_found: { label: "inconclusive", tone: "warning" },
  failed: { label: "failed", tone: "danger" },
  cancelled: { label: "cancelled", tone: "neutral" },
};

const CONDITION: Record<BisectPredicateKind, (value: string) => string> = {
  check: (value) => (value ? `${value} fails` : "a check or package fails"),
  closure_delta: (value) => `a closure grows by more than ${value} MiB`,
  no_cve: (value) => (value ? `${value.toUpperCase()} comes in` : "a new CVE comes in"),
};

function BisectRun({ path, run, onCancel }: { path: string; run: BisectRunView; onCancel: () => void }) {
  const status = RUN_STATUS[run.status] ?? { label: run.status, tone: "neutral" as const };
  const commitLink = (commit: string) => (
    <a
      href={projectHref(path, "/flake/[...rev]", { rev: [commitRev(commit)] })}
      className="font-semibold text-foreground hover:underline"
    >
      {shortId(commit)}
    </a>
  );
  const compare = (from: string, to: string, label: string) => (
    <a
      href={compareHref(path, { from: shortId(from), to: shortId(to), fromId: from, toId: to })}
      className="text-accent hover:underline"
    >
      {label} →
    </a>
  );
  return (
    <li className="flex flex-col gap-1.5 rounded-md border bg-card p-2.5 text-caption">
      <div className="flex flex-wrap items-center gap-2">
        <span className="font-mono font-bold text-foreground">Bisect #{run.id}</span>
        <Badge tone={status.tone} size="sm">
          {status.label}
        </Badge>
        <span className="text-muted-foreground">
          {CONDITION[run.predicateKind](run.predicateValue)} ({run.system}) in{" "}
          <span className="font-mono">
            {shortId(run.goodCommit)}..{shortId(run.badCommit)}
          </span>
          , {run.totalCommits} commits
        </span>
        <div className="flex-1" />
        {run.canCancel && (
          <Button type="button" size="sm" variant="secondary" onClick={onCancel}>
            Cancel
          </Button>
        )}
      </div>
      {run.summary !== null && <p className="text-foreground">{run.summary}</p>}
      {run.detailsHidden && (
        <p className="text-muted-foreground">
          Details are hidden, because these commits use an input that you can&apos;t read.
        </p>
      )}
      {run.culpritCommit !== null && run.culpritParent !== null ? (
        <>
          <p className="flex flex-wrap items-center gap-2 font-mono">
            <span className="text-muted-foreground">Culprit:</span>
            {commitLink(run.culpritCommit)}
            {compare(run.culpritParent, run.culpritCommit, "Compare with parent")}
          </p>
          <CulpritChanges path={path} runId={run.id} />
        </>
      ) : (
        run.lastGood !== null &&
        run.firstBad !== null && (
          <p className="flex flex-wrap items-center gap-2 font-mono">
            <span className="text-muted-foreground">Left:</span>
            <span>
              {commitLink(run.lastGood)} (good) .. {commitLink(run.firstBad)} (bad)
            </span>
            {compare(run.lastGood, run.firstBad, "Compare")}
          </p>
        )
      )}
      {run.steps.length > 0 && (
        <details className="text-[11px] text-muted-foreground">
          <summary className="cursor-pointer hover:text-foreground">
            {run.steps.length} tested {plural(run.steps.length, "commit")}
          </summary>
          <ul className="mt-1 flex flex-col gap-0.5 font-mono">
            {run.steps.map((step) => (
              <li key={step.step}>
                #{step.step} {shortId(step.commitId)} →{" "}
                <span
                  className={step.outcome === "bad" ? "text-destructive" : step.outcome === "good" ? "text-success" : ""}
                >
                  {step.outcome}
                </span>
                {step.reusedCache ? " [earlier job]" : ""}
                {step.detail && ` · ${step.detail}`}
              </li>
            ))}
          </ul>
        </details>
      )}
    </li>
  );
}

/** What the found commit changed in derivations and closures, loaded when it is opened. */
function CulpritChanges({ path, runId }: { path: string; runId: number }) {
  const [open, setOpen] = React.useState(false);
  return (
    <details onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary className="cursor-pointer text-muted-foreground hover:text-foreground">What it changed</summary>
      <div className="mt-1.5 flex flex-col gap-1.5">{open && <CulpritChangeList path={path} runId={runId} />}</div>
    </details>
  );
}

function CulpritChangeList({ path, runId }: { path: string; runId: number }) {
  const { data: run, error } = useLoad(() => getBisectRun(path, runId), [path, runId]);
  if (error !== null) return <p className="text-destructive">{error}</p>;
  if (run === undefined) return <p className="text-muted-foreground">Loading…</p>;
  const changes = run.culpritChanges;
  if (changes === null) {
    return <p className="text-muted-foreground">One of the two commits was never evaluated, or its details are hidden.</p>;
  }
  if (changes.length === 0) return <p className="text-muted-foreground">No output changed.</p>;
  return changes.map((change) => (
    <div key={outputPath(change)} className="flex flex-col gap-1">
      <span className="font-mono text-foreground">{change.change} {outputPath(change)}</span>
      {change.closureDiff && <ClosureDiffView diff={change.closureDiff} />}
      {change.drvDiff && <DrvDiffView diff={change.drvDiff} />}
      {change.drvDiffNote && <p className="text-muted-foreground">{change.drvDiffNote}</p>}
    </div>
  ));
}
