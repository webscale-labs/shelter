"use client";

import * as React from "react";
import {
  type EffectRunView,
  projectEffects,
  retryProjectEffect,
  rollbackProjectEffect,
} from "$/ci_effects";
import { type CiScheduleSummary, projectCiSchedules } from "$/ci_schedules";
import { errorMessage } from "@/components/problem";
import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { formatSeconds, shortId } from "@/lib/format";
import { changeHref } from "@/lib/project-route";

function effectTone(status: string): "neutral" | "accent" | "success" | "warning" | "danger" | "outline" {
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
 * First-class Deployments & Hercules CI Effects card on the Flake page: shows per-bookmark effect
 * runs, scheduled next-run times, secret & SSH CA audit trails, explicit `File`-secret warnings,
 * manual retry, and one-click rollback to an earlier passed commit.
 */
export function FlakeEffectsCard({ path }: { path: string }) {
  const [runs, setRuns] = React.useState<EffectRunView[] | null>(null);
  const [schedules, setSchedules] = React.useState<CiScheduleSummary[]>([]);
  const [bookmarkFilter, setBookmarkFilter] = React.useState<string>("all");
  const [busyId, setBusyId] = React.useState<number | null>(null);
  const [confirmRollbackId, setConfirmRollbackId] = React.useState<number | null>(null);
  const [actionError, setActionError] = React.useState<string | null>(null);

  const load = React.useCallback(() => {
    projectEffects(path, null, null, 20).then(
      (data) => setRuns(data),
      () => setRuns([]),
    );
    projectCiSchedules(path).then(
      (all) => setSchedules(all.filter((s) => s.kind === "hercules_effect")),
      () => setSchedules([]),
    );
  }, [path]);

  React.useEffect(() => {
    load();
  }, [load]);

  const bookmarks = React.useMemo(() => {
    const set = new Set<string>();
    for (const run of runs ?? []) {
      if (run.bookmark) set.add(run.bookmark);
    }
    return [...set].sort();
  }, [runs]);

  const visible = React.useMemo(() => {
    if (!runs) return [];
    if (bookmarkFilter === "all") return runs;
    return runs.filter((run) => run.bookmark === bookmarkFilter);
  }, [runs, bookmarkFilter]);

  if (runs === null) return null;
  if (runs.length === 0 && schedules.length === 0) return null;

  const latestPassedByKey = new Map<string, number>();
  for (const run of runs) {
    if (run.status === "passed") {
      const key = `${run.bookmark ?? ""}:${run.effectName}`;
      if (!latestPassedByKey.has(key)) latestPassedByKey.set(key, run.id);
    }
  }

  const handleRetry = async (jobId: number) => {
    setBusyId(jobId);
    setActionError(null);
    try {
      await retryProjectEffect(path, jobId);
      load();
    } catch (err) {
      setActionError(errorMessage(err));
    } finally {
      setBusyId(null);
    }
  };

  const handleRollback = async (jobId: number) => {
    setBusyId(jobId);
    setActionError(null);
    try {
      await rollbackProjectEffect(path, jobId);
      setConfirmRollbackId(null);
      load();
    } catch (err) {
      setActionError(errorMessage(err));
    } finally {
      setBusyId(null);
    }
  };

  return (
    <Card className="min-w-0 gap-3">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="text-label font-bold text-foreground">Deployments &amp; Effects</h2>
        <Badge tone="neutral" size="sm">
          {runs.length}
        </Badge>
        <div className="flex-1" />
        {bookmarks.length > 1 && (
          <div className="flex flex-wrap items-center gap-1">
            <Button
              type="button"
              size="sm"
              variant={bookmarkFilter === "all" ? "secondary" : "ghost"}
              onClick={() => setBookmarkFilter("all")}
            >
              All
            </Button>
            {bookmarks.map((bm) => (
              <Button
                key={bm}
                type="button"
                size="sm"
                variant={bookmarkFilter === bm ? "secondary" : "ghost"}
                onClick={() => setBookmarkFilter(bm)}
              >
                {bm}
              </Button>
            ))}
          </div>
        )}
      </div>

      {schedules.length > 0 && (
        <div className="flex flex-wrap items-center gap-2 rounded-md border bg-card-muted/50 px-3 py-2 text-caption text-muted-foreground">
          <span className="font-semibold text-foreground">Scheduled effects:</span>
          {schedules.map((sched) => (
            <span key={sched.id} className="inline-flex items-center gap-1.5">
              <span className="font-mono text-foreground">{sched.targetName}</span>
              <Badge tone={sched.enabled ? "accent" : "outline"} size="sm">
                {sched.enabled ? "enabled" : "paused"}
              </Badge>
              {sched.enabled && sched.nextRunAt && <Time value={sched.nextRunAt} prefix="next" />}
            </span>
          ))}
        </div>
      )}

      {actionError && (
        <Alert tone="danger">
          <AlertDescription>{actionError}</AlertDescription>
        </Alert>
      )}

      {visible.length === 0 ? (
        <p className="text-caption text-muted-foreground">No effect runs recorded yet for this filter.</p>
      ) : (
        <ul className="divide-y divide-border">
          {visible.map((run) => {
            const active = run.status === "queued" || run.status === "running";
            const retryable = run.status === "failed" || run.status === "timed_out" || run.status === "error";
            const key = `${run.bookmark ?? ""}:${run.effectName}`;
            const isRollbackCandidate = run.status === "passed" && latestPassedByKey.get(key) !== run.id;
            const res = run.result;
            const hasFileSecrets = (res?.entersVmSecrets.length ?? 0) > 0;

            return (
              <li key={run.id} className="flex flex-col gap-2 py-2.5 first:pt-0 last:pb-0">
                <div className="flex flex-wrap items-center gap-2 text-caption">
                  <Badge tone={effectTone(run.status)} size="sm">
                    {active && <BadgeDot pulse />}
                    {run.status}
                  </Badge>
                  <span className="font-mono font-semibold text-foreground">{run.effectName}</span>
                  {run.bookmark && (
                    <Badge tone="outline" size="sm">
                      {run.bookmark}
                    </Badge>
                  )}
                  <a
                    href={changeHref(path, run.commitId)}
                    className="font-mono text-accent hover:text-accent-hover hover:underline"
                  >
                    {shortId(run.commitId)}
                  </a>
                  <span className="text-muted-foreground">{run.targetSystem}</span>
                  {res && res.durationMs > 0 && (
                    <span className="text-muted-foreground">· {formatSeconds(res.durationMs / 1000)}</span>
                  )}

                  <div className="ms-auto flex items-center gap-1.5">
                    {retryable && (
                      <Button
                        type="button"
                        size="sm"
                        variant="secondary"
                        disabled={busyId === run.id}
                        onClick={() => void handleRetry(run.id)}
                      >
                        {busyId === run.id ? "Queueing…" : "Retry"}
                      </Button>
                    )}
                    {isRollbackCandidate && confirmRollbackId !== run.id && (
                      <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        disabled={busyId === run.id}
                        onClick={() => setConfirmRollbackId(run.id)}
                      >
                        Rollback
                      </Button>
                    )}
                    {confirmRollbackId === run.id && (
                      <>
                        <Button
                          type="button"
                          size="sm"
                          variant="destructive"
                          disabled={busyId === run.id}
                          onClick={() => void handleRollback(run.id)}
                        >
                          {busyId === run.id ? "Rolling back…" : `Confirm rollback to ${shortId(run.commitId)}`}
                        </Button>
                        <Button
                          type="button"
                          size="sm"
                          variant="ghost"
                          onClick={() => setConfirmRollbackId(null)}
                        >
                          Cancel
                        </Button>
                      </>
                    )}
                  </div>
                </div>

                {res && (
                  <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-caption text-muted-foreground">
                    {res.hostsUsed.length > 0 && (
                      <span>
                        Hosts: <span className="font-mono text-foreground">{res.hostsUsed.join(", ")}</span>
                      </span>
                    )}
                    {res.secretsUsed.length > 0 && (
                      <span>
                        Secrets: <span className="font-mono text-foreground">{res.secretsUsed.join(", ")}</span>
                      </span>
                    )}
                    {res.sshSignCount > 0 && (
                      <span>
                        SSH CA: <span className="font-mono text-foreground">{res.sshSignCount} sign(s)</span>
                        {res.caKeyId ? ` (${res.caKeyId})` : ""}
                      </span>
                    )}
                  </div>
                )}

                {hasFileSecrets && res && (
                  <Alert tone="warning">
                    <AlertTitle>File-kind secret entered the VM</AlertTitle>
                    <AlertDescription>
                      Real values for <span className="font-mono">{res.entersVmSecrets.join(", ")}</span> were mounted
                      inside the effect VM rather than substituted in the host proxy.
                    </AlertDescription>
                  </Alert>
                )}

                {run.log && (
                  <details className="text-caption">
                    <summary className="cursor-pointer text-muted-foreground hover:text-foreground">
                      View effect log
                    </summary>
                    <pre className="mt-1.5 max-h-64 overflow-auto rounded-md border bg-card-muted px-3 py-2 font-mono text-[12px]/[18px] whitespace-pre-wrap break-words text-foreground">
                      {run.log}
                    </pre>
                  </details>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </Card>
  );
}
