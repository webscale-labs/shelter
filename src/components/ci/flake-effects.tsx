"use client";

import * as React from "react";
import {
  type EffectRunView,
  projectEffectRun,
  projectEffects,
  retryProjectEffect,
  rollbackProjectEffect,
} from "$/ci_effects";
import { type CiScheduleSummary, projectCiSchedules } from "$/ci_schedules";
import { JobDebugControls } from "@/components/ci/job-debug-controls";
import { errorMessage } from "@/components/problem";
import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { formatSeconds, shortId } from "@/lib/format";
import { changeHref } from "@/lib/project-route";

/** While an effect waits or runs, how often to load the runs and the open logs. */
const POLL_MS = 4_000;

function effectTone(status: string): "neutral" | "warning" | "success" | "danger" | "outline" {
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

/** What started a run, other than the push that the bookmark badge already says. */
const TRIGGERS: Record<string, string> = {
  schedule: "scheduled",
  retry: "retry",
  rollback: "rollback",
  deploy: "deployed by hand",
};

/** Sent when a card of the page started an effect, so that the others load what they show of it again. */
const EFFECTS_CHANGED = "shelter:effects-changed";

export function announceEffects() {
  window.dispatchEvent(new Event(EFFECTS_CHANGED));
}

/** Calls `reload` when an effect was started on this page. */
export function useEffectsChanged(reload: () => void) {
  React.useEffect(() => {
    window.addEventListener(EFFECTS_CHANGED, reload);
    return () => window.removeEventListener(EFFECTS_CHANGED, reload);
  }, [reload]);
}

function isActive(run: EffectRunView): boolean {
  return run.status === "queued" || run.status === "running";
}

/** The newest effect runs of the project at `path`, loaded again until the last one has ended. */
export function useEffectRuns(path: string) {
  const [runs, setRuns] = React.useState<EffectRunView[] | null>(null);
  const [error, setError] = React.useState<string | null>(null);
  const [version, setVersion] = React.useState(0);
  const reload = React.useCallback(() => setVersion((current) => current + 1), []);
  useEffectsChanged(reload);

  React.useEffect(() => {
    let active = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    projectEffects(path, null, null, 20).then(
      (data) => {
        if (!active) return;
        setRuns(data);
        setError(null);
        if (data.some(isActive)) timer = setTimeout(reload, POLL_MS);
      },
      (err: unknown) => {
        if (active) setError(errorMessage(err));
      },
    );
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [path, version, reload]);

  return { runs, error };
}

/**
 * The project's effects: its runs by bookmark with their logs, the secrets and hosts they used, retry
 * and rollback for maintainers, and when its scheduled effects run next.
 */
export function FlakeEffectsCard({ path }: { path: string }) {
  const { runs, error } = useEffectRuns(path);
  const [schedules, setSchedules] = React.useState<CiScheduleSummary[]>([]);
  const [scheduleError, setScheduleError] = React.useState<string | null>(null);
  const [bookmarkFilter, setBookmarkFilter] = React.useState<string>("all");

  React.useEffect(() => {
    let active = true;
    projectCiSchedules(path).then(
      (all) => {
        if (active) setSchedules(all.filter((s) => s.kind === "hercules_effect"));
      },
      (err: unknown) => {
        if (active) setScheduleError(errorMessage(err));
      },
    );
    return () => {
      active = false;
    };
  }, [path]);

  const bookmarks = React.useMemo(() => {
    const names = new Set<string>();
    for (const run of runs ?? []) {
      if (run.bookmark) names.add(run.bookmark);
    }
    return [...names].sort();
  }, [runs]);

  const problem = error ?? scheduleError;
  if (problem === null && (runs === null || (runs.length === 0 && schedules.length === 0))) return null;
  const all = runs ?? [];
  const visible = bookmarkFilter === "all" ? all : all.filter((run) => run.bookmark === bookmarkFilter);

  return (
    <Card className="min-w-0 gap-3">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="text-label font-bold text-foreground">Deployments &amp; Effects</h2>
        <Badge tone="neutral" size="sm">
          {all.length}
        </Badge>
        <div className="flex-1" />
        {bookmarks.length > 1 && (
          <div className="flex flex-wrap items-center gap-1">
            {["all", ...bookmarks].map((name) => (
              <Button
                key={name}
                type="button"
                size="sm"
                variant={bookmarkFilter === name ? "secondary" : "ghost"}
                aria-pressed={bookmarkFilter === name}
                onClick={() => setBookmarkFilter(name)}
              >
                {name === "all" ? "All" : name}
              </Button>
            ))}
          </div>
        )}
      </div>

      {problem !== null && (
        <Alert tone="danger">
          <AlertDescription>The effects could not be loaded: {problem}</AlertDescription>
        </Alert>
      )}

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

      {visible.length === 0 ? (
        runs !== null && <p className="text-caption text-muted-foreground">No effect has run yet.</p>
      ) : (
        <EffectRunList path={path} runs={visible} />
      )}
    </Card>
  );
}

/** `runs`, newest first, with the actions that the viewer may take. */
export function EffectRunList({ path, runs }: { path: string; runs: EffectRunView[] }) {
  const [busyId, setBusyId] = React.useState<number | null>(null);
  const [confirmRollbackId, setConfirmRollbackId] = React.useState<number | null>(null);
  const [actionError, setActionError] = React.useState<string | null>(null);

  // A rollback goes back from the last run of an effect, also to the run before one that failed.
  const seen = new Set<string>();
  const last = new Set<number>();
  for (const run of runs) {
    const key = `${run.bookmark ?? ""}:${run.targetSystem}:${run.effectName}`;
    if (run.status === "superseded" || seen.has(key)) continue;
    seen.add(key);
    last.add(run.id);
  }

  const start = async (jobId: number, action: (path: string, jobId: number) => Promise<unknown>) => {
    setBusyId(jobId);
    setActionError(null);
    try {
      await action(path, jobId);
      setConfirmRollbackId(null);
      announceEffects();
    } catch (err) {
      setActionError(errorMessage(err));
    } finally {
      setBusyId(null);
    }
  };

  return (
    <>
      {actionError && (
        <Alert tone="danger">
          <AlertDescription>{actionError}</AlertDescription>
        </Alert>
      )}
      <ul className="divide-y divide-border">
        {runs.map((run) => {
          const retryable = run.status === "failed" || run.status === "timed_out" || run.status === "error";
          const res = run.result;
          const trigger = run.trigger === null ? undefined : TRIGGERS[run.trigger];
          return (
            <li key={run.id} className="flex flex-col gap-2 py-2.5 first:pt-0 last:pb-0">
              <div className="flex flex-wrap items-center gap-2 text-caption">
                <Badge tone={effectTone(run.status)} size="sm">
                  {isActive(run) && <BadgeDot pulse />}
                  {run.status.replace("_", " ")}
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
                {trigger && <span className="text-muted-foreground">· {trigger}</span>}
                {res && res.durationMs > 0 && (
                  <span className="text-muted-foreground">· {formatSeconds(res.durationMs)}</span>
                )}
                {run.finishedAt && <Time value={run.finishedAt} className="text-muted-foreground" />}

                {run.canStart && (
                  <div className="ms-auto flex items-center gap-1.5">
                    {retryable && (
                      <Button
                        type="button"
                        size="sm"
                        variant="secondary"
                        disabled={busyId !== null}
                        onClick={() => void start(run.id, retryProjectEffect)}
                      >
                        {busyId === run.id ? "Queueing…" : "Retry"}
                      </Button>
                    )}
                    {run.status === "passed" && !last.has(run.id) && confirmRollbackId !== run.id && (
                      <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        disabled={busyId !== null}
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
                          disabled={busyId !== null}
                          onClick={() => void start(run.id, rollbackProjectEffect)}
                        >
                          {busyId === run.id ? "Rolling back…" : `Confirm rollback to ${shortId(run.commitId)}`}
                        </Button>
                        <Button type="button" size="sm" variant="ghost" onClick={() => setConfirmRollbackId(null)}>
                          Cancel
                        </Button>
                      </>
                    )}
                  </div>
                )}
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
                      SSH: <span className="font-mono text-foreground">{res.sshSignCount}</span>{" "}
                      {res.sshSignCount === 1 ? "signature" : "signatures"}
                      {res.caKeyId ? ` (${res.caKeyId})` : ""}
                    </span>
                  )}
                </div>
              )}

              {res && res.entersVmSecrets.length > 0 && (
                <Alert tone="warning">
                  <AlertTitle>File secrets entered the VM</AlertTitle>
                  <AlertDescription>
                    The effect could read the values of{" "}
                    <span className="font-mono">{res.entersVmSecrets.join(", ")}</span>. Those of other secrets stay on
                    the host.
                  </AlertDescription>
                </Alert>
              )}

              {/* A debug VM runs the effect with what a dry run gets. */}
              <JobDebugControls projectPath={path} jobId={run.id} status={run.status} />
              {run.status !== "queued" && run.status !== "superseded" && <EffectLog path={path} run={run} />}
            </li>
          );
        })}
      </ul>
    </>
  );
}

/** The log of `run`, loaded when it is opened, and again while the effect runs. */
function EffectLog({ path, run }: { path: string; run: EffectRunView }) {
  const [open, setOpen] = React.useState(false);
  const [log, setLog] = React.useState<string | null | undefined>(undefined);
  const [error, setError] = React.useState<string | null>(null);

  React.useEffect(() => {
    if (!open) return;
    let active = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const load = () => {
      projectEffectRun(path, run.id).then(
        (loaded) => {
          if (!active) return;
          setLog(loaded.log);
          setError(null);
          if (loaded.status === "running") timer = setTimeout(load, POLL_MS);
        },
        (err: unknown) => {
          if (active) setError(errorMessage(err));
        },
      );
    };
    load();
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [open, path, run.id, run.status]);

  return (
    <details className="text-caption" onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary className="cursor-pointer text-muted-foreground hover:text-foreground">View effect log</summary>
      {error !== null ? (
        <p role="alert" className="mt-1.5 text-destructive">
          The log could not be loaded: {error}
        </p>
      ) : log === undefined ? (
        <p className="mt-1.5 text-muted-foreground">Loading the log…</p>
      ) : log === null || log === "" ? (
        <p className="mt-1.5 text-muted-foreground">There is no log that you may read.</p>
      ) : (
        <pre className="mt-1.5 max-h-64 overflow-auto rounded-md border bg-card-muted px-3 py-2 font-mono text-[12px]/[18px] whitespace-pre-wrap break-words text-foreground">
          {log}
        </pre>
      )}
    </details>
  );
}
