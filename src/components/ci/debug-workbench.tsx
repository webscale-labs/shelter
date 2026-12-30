import * as React from "react";
import type { BuildGraph } from "$/ci_graph";
import { BuildLog } from "@/components/ci/build-log";
import { errorMessage } from "@/components/problem";
import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Label } from "@/components/ui/label";
import { copyWithToast } from "@/lib/clipboard";
import { scratchHref } from "@/lib/project-route";
import { CHANGE_TONES } from "@/lib/sandbox-status";

const DebugTerminalPane = React.lazy(() => import("@/components/ci/debug-terminal-pane"));

/** A live debug VM of the user, which can be on another job. */
interface DebugSession {
  session_id: string;
  job_id: number;
  project_path: string;
  mode: "snapshot" | "cold_boot";
  status: "active" | "closing";
  build_dirs: string[];
  checkpoints: string[];
  /** Why the VM doesn't go on where the failed build ended, although that was saved. */
  notice: string | null;
  preparation_log: string;
  /** Runs the failed effect in the VM; empty if the job ran none. */
  effect_command: string[];
  expires_at: string;
}

interface DebugDiff {
  diff: string;
  truncated: boolean;
  changes_truncated: boolean;
  changes: Array<{
    path: string;
    kind: "added" | "modified" | "removed";
    type: "file" | "symlink";
    executable: boolean;
  }>;
}

interface DebugRebuild {
  passed: boolean;
  status: string;
  log: string;
  graph: BuildGraph | null;
  build_dirs: string[];
}

interface DebugExec {
  stdout: string;
  stderr: string;
  exit_code: number | null;
  timed_out: boolean;
}

/** What the last rebuild or run of the effect came to. */
interface Outcome {
  title: string;
  passed: boolean;
  status: string;
  log: string;
  graph: BuildGraph | null;
}

interface DebugPromotion {
  scratch_run_id: number;
  jj_bring_back_command: string;
}

/** An error answer of the REST API. */
class DebugApiError extends Error {
  readonly code: string | undefined;
  readonly details: { sessions?: DebugSession[] } | undefined;

  constructor(
    status: number,
    body: { code?: string; message?: string; details?: { sessions?: DebugSession[] } } | null,
  ) {
    super(body?.message ?? `The server answered with status ${status}.`);
    this.code = body?.code;
    this.details = body?.details;
  }
}

/** Whether a request failed because its VM has ended: it was idle, ran out of time, or was stopped. */
function vmEnded(err: unknown): boolean {
  return err instanceof DebugApiError && (err.code === "debug_session_not_found" || err.code === "session_closed");
}

async function debugApi<T>(method: string, url: string, body?: object): Promise<T> {
  const response = await fetch(url, {
    method,
    headers: { "Content-Type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  // A proxy in between may answer with something else.
  const data = response.status === 204 ? null : await response.json().catch(() => null);
  if (!response.ok) throw new DebugApiError(response.status, data);
  return data as T;
}

function sessionsUrl(projectPath: string, jobId: number): string {
  return `/api/v1/projects/${projectPath}/ci/jobs/${jobId}/debug-sessions`;
}

/** The URL of `session`, whose job and project need not be those of the page. */
function sessionUrl(session: DebugSession): string {
  const id = encodeURIComponent(session.session_id);
  return `${sessionsUrl(session.project_path, session.job_id)}/${id}`;
}

type Action = "stop" | "checkpoint" | "reset" | "diff" | "rebuild" | "effect" | "promote";

/** The debug VM of a job: a terminal beside what changed, rebuilds, and the way to a scratch run. */
export function DebugWorkbench({
  projectPath,
  jobId,
  open,
  onOpenChange,
}: {
  projectPath: string;
  jobId: number;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const terminalRef = React.useRef<HTMLDivElement | null>(null);
  const [session, setSession] = React.useState<DebugSession | null>(null);
  /** The user's other VMs, which count against the same limit. */
  const [others, setOthers] = React.useState<DebugSession[]>([]);
  const [starting, setStarting] = React.useState(false);
  const startingRef = React.useRef(false);
  const [startError, setStartError] = React.useState<string | null>(null);
  const [drvEnv, setDrvEnv] = React.useState("");
  /** Each one is another state of the VM, whose terminals ended with the one before. */
  const [epoch, setEpoch] = React.useState(0);

  const [busy, setBusy] = React.useState<Action | null>(null);
  const [actionError, setActionError] = React.useState<string | null>(null);
  const [diff, setDiff] = React.useState<DebugDiff | null>(null);
  const [outcome, setOutcome] = React.useState<Outcome | null>(null);
  const [promoted, setPromoted] = React.useState<DebugPromotion | null>(null);

  const attach = (next: DebugSession | null) => {
    setSession(next);
    setDrvEnv("");
    setDiff(null);
    setOutcome(null);
    setPromoted(null);
    setActionError(null);
  };

  /** Goes on with the user's VM of this job, or starts one. */
  const start = async () => {
    // The dialog can be closed and opened again during a start.
    if (startingRef.current) return;
    startingRef.current = true;
    setStarting(true);
    setStartError(null);
    try {
      const url = sessionsUrl(projectPath, jobId);
      const live = (await debugApi<DebugSession[]>("GET", url)).filter((vm) => vm.status === "active");
      if (session !== null && live.some((vm) => vm.session_id === session.session_id)) return;
      attach(null);
      const own = live.filter((vm) => vm.job_id === jobId).at(-1);
      setOthers(live.filter((vm) => vm !== own));
      attach(own ?? (await debugApi<DebugSession>("POST", url, {})));
    } catch (err) {
      setStartError(errorMessage(err));
      if (err instanceof DebugApiError && err.details?.sessions) setOthers(err.details.sessions);
    } finally {
      startingRef.current = false;
      setStarting(false);
    }
  };

  const startRef = React.useRef(start);
  React.useEffect(() => {
    startRef.current = start;
  });
  React.useEffect(() => {
    if (open) void startRef.current();
    // Only on opening: a VM that was stopped stays so until the user asks for another.
  }, [open]);

  const act = async (action: Action, work: () => Promise<void>) => {
    setBusy(action);
    setActionError(null);
    try {
      await work();
    } catch (err) {
      if (vmEnded(err)) {
        attach(null);
        // What was asked for by stopping it.
        if (action !== "stop") setActionError("The debug VM has ended.");
        return;
      }
      setActionError(errorMessage(err));
    } finally {
      setBusy(null);
    }
  };

  const stopOther = async (other: DebugSession) => {
    setStartError(null);
    try {
      await debugApi("DELETE", sessionUrl(other));
    } catch (err) {
      if (!vmEnded(err)) {
        setStartError(errorMessage(err));
        return;
      }
    }
    setOthers((all) => all.filter((vm) => vm.session_id !== other.session_id));
  };

  const loadDiff = async (current: DebugSession) => {
    setDiff(await debugApi<DebugDiff>("GET", `${sessionUrl(current)}/diff`));
  };

  const reset = (current: DebugSession, checkpoint: string | null) =>
    act("reset", async () => {
      const { build_dirs } = await debugApi<{ build_dirs: string[] }>("POST", `${sessionUrl(current)}/reset`, {
        checkpoint_id: checkpoint,
      });
      setSession({ ...current, build_dirs });
      setDrvEnv((dir) => (build_dirs.includes(dir) ? dir : ""));
      setEpoch((count) => count + 1);
      await loadDiff(current);
    });

  const rebuild = (current: DebugSession) =>
    act("rebuild", async () => {
      const result = await debugApi<DebugRebuild>("POST", `${sessionUrl(current)}/rebuild`, { targets: [] });
      setOutcome({ title: "Offline Rebuild", ...result });
      setSession({ ...current, build_dirs: result.build_dirs });
    });

  const runEffect = (current: DebugSession) =>
    act("effect", async () => {
      const result = await debugApi<DebugExec>("POST", `${sessionUrl(current)}/exec`, {
        argv: current.effect_command,
        timeout_secs: 600,
      });
      setOutcome({
        title: "Effect without a network",
        passed: result.exit_code === 0,
        status: result.timed_out ? "timed out" : result.exit_code === 0 ? "passed" : `exit ${result.exit_code ?? "?"}`,
        log: result.stderr + result.stdout,
        graph: null,
      });
    });

  const checkpoint = (current: DebugSession) =>
    act("checkpoint", async () => {
      const { checkpoints } = await debugApi<{ checkpoints: string[] }>("POST", `${sessionUrl(current)}/checkpoint`, {});
      setSession({ ...current, checkpoints });
    });

  const stop = (current: DebugSession) =>
    act("stop", async () => {
      await debugApi("DELETE", sessionUrl(current));
      attach(null);
    });

  const promote = (current: DebugSession) =>
    act("promote", async () => {
      setPromoted(await debugApi<DebugPromotion>("POST", `${sessionUrl(current)}/promote`, {}));
    });

  /** A button for `action`, which says `doing` while it runs. The VM does one thing at a time. */
  const button = (
    action: Action,
    label: string,
    doing: string,
    onClick: () => Promise<void>,
    variant: "primary" | "secondary" | "destructive" = "secondary",
  ) => (
    <Button size="sm" variant={variant} disabled={busy !== null} onClick={() => void onClick()}>
      {busy === action ? doing : label}
    </Button>
  );

  return (
    <Dialog
      open={open}
      // Closing ends the shell, and a press outside may only be meant to leave it.
      disablePointerDismissal
      onOpenChange={(next, details) => {
        // Escape belongs to the shell.
        if (!next && details.reason === "escape-key" && terminalRef.current?.contains(document.activeElement)) {
          details.cancel();
          return;
        }
        onOpenChange(next);
      }}
    >
      <DialogContent className="flex max-h-[90vh] flex-col gap-3 overflow-hidden sm:max-w-6xl">
        <DialogHeader>
          <DialogTitle className="flex flex-wrap items-center gap-2">
            <span>Debug VM · Job #{jobId}</span>
            {session && (
              <>
                <Badge size="sm" tone={session.mode === "snapshot" ? "success" : "neutral"}>
                  {session.mode === "snapshot" ? "failed build" : "booted from the commit"}
                </Badge>
                <Badge size="sm" tone="outline">
                  Airgapped
                </Badge>
              </>
            )}
          </DialogTitle>
          <DialogDescription>
            Read-only <code className="font-mono">/source</code> · writable{" "}
            <code className="font-mono">/workspace</code> · no network or secrets.
            {session && (
              <>
                {" "}The VM goes on when you close this window, and <Time value={session.expires_at} prefix="ends" />
                {" "}or when it is idle.
              </>
            )}
          </DialogDescription>
        </DialogHeader>

        {startError && (
          <Alert tone="danger" className="shrink-0">
            <AlertTitle>Could not open debug VM</AlertTitle>
            <AlertDescription>{startError}</AlertDescription>
          </Alert>
        )}
        {actionError && (
          <Alert tone="danger" className="shrink-0">
            <AlertDescription>{actionError}</AlertDescription>
          </Alert>
        )}

        {session?.notice && (
          <Alert className="shrink-0">
            <AlertDescription>{session.notice}</AlertDescription>
          </Alert>
        )}

        {starting && !session && (
          <div role="status" className="flex items-center gap-2 py-8 text-label text-muted-foreground">
            <BadgeDot pulse />
            <span>Starting airgapped debug VM. Without a snapshot this takes a few minutes…</span>
          </div>
        )}

        {!session && !starting && (
          <div className="flex flex-col items-start gap-3">
            {others.length > 0 && (
              <div className="w-full">
                <h3 className="text-caption font-semibold">Your other debug VMs</h3>
                <ul className="mt-1 divide-y divide-border rounded-md border">
                  {others.map((vm) => (
                    <li
                      key={vm.session_id}
                      className="flex items-center justify-between gap-2 px-2.5 py-1.5 text-caption"
                    >
                      <span className="min-w-0 truncate font-mono">
                        {vm.project_path} · job #{vm.job_id}
                      </span>
                      <Button
                        type="button"
                        size="sm"
                        variant="destructive"
                        aria-label={`Stop the VM of job #${vm.job_id}`}
                        onClick={() => void stopOther(vm)}
                      >
                        Stop VM
                      </Button>
                    </li>
                  ))}
                </ul>
              </div>
            )}
            <Button type="button" size="sm" onClick={() => void start()}>
              Start debug VM
            </Button>
          </div>
        )}

        {session && (
          <div className="grid min-h-0 flex-1 grid-cols-1 gap-3 overflow-y-auto lg:grid-cols-12 lg:overflow-hidden">
            <div className="flex flex-col gap-2 lg:col-span-7 lg:min-h-0">
              <div className="flex flex-wrap items-center gap-2">
                <Label htmlFor="debug-drv-env" className="text-caption text-muted-foreground">
                  Environment
                </Label>
                <select
                  id="debug-drv-env"
                  value={drvEnv}
                  onChange={(e) => setDrvEnv(e.target.value)}
                  className="h-8 min-w-48 flex-1 rounded-md border bg-background px-2 font-mono text-caption text-foreground"
                >
                  <option value="">/workspace (repo checkout)</option>
                  {session.build_dirs.map((dir) => (
                    <option key={dir} value={dir}>
                      {dir} (failed drv env)
                    </option>
                  ))}
                </select>
                {button("checkpoint", "Checkpoint", "Saving…", () => checkpoint(session))}
                {button("reset", "Rewind", "Rewinding…", () => reset(session, null))}
                {button("stop", "Stop VM", "Stopping…", () => stop(session), "destructive")}
              </div>

              {session.checkpoints.length > 0 && (
                <div className="flex flex-wrap items-center gap-1.5 text-caption text-muted-foreground">
                  <span>Checkpoints:</span>
                  {session.checkpoints.map((id) => (
                    <Button
                      key={id}
                      type="button"
                      size="sm"
                      variant="ghost"
                      disabled={busy !== null}
                      onClick={() => void reset(session, id)}
                    >
                      Rewind to {id}
                    </Button>
                  ))}
                </div>
              )}
              {session.preparation_log && (
                <details className="text-caption text-muted-foreground">
                  <summary>Build inputs</summary>
                  <pre className="max-h-40 overflow-auto rounded-md border bg-card-muted p-2 font-mono text-[11px] whitespace-pre-wrap break-words">
                    {session.preparation_log}
                  </pre>
                </details>
              )}

              <div ref={terminalRef} className="flex flex-1 flex-col lg:min-h-0">
                <React.Suspense
                  fallback={
                    <div className="flex min-h-[380px] items-center justify-center rounded-md border bg-[#121116] font-mono text-caption text-white/70">
                      Loading terminal…
                    </div>
                  }
                >
                  <DebugTerminalPane
                    projectPath={projectPath}
                    jobId={jobId}
                    sessionId={session.session_id}
                    drvEnv={drvEnv || null}
                    epoch={epoch}
                  />
                </React.Suspense>
              </div>
            </div>

            <div className="flex flex-col gap-3 lg:col-span-5 lg:min-h-0 lg:overflow-y-auto lg:pe-px">
              <div className="flex flex-wrap items-center gap-2">
                {button("diff", "Refresh Diff", "Diffing…", () => act("diff", () => loadDiff(session)))}
                {button("rebuild", "Run Offline Rebuild", "Rebuilding…", () => rebuild(session), "primary")}
                {session.effect_command.length > 0 &&
                  button("effect", "Run Effect", "Running…", () => runEffect(session), "primary")}
                {button("promote", "Promote to Scratch Run", "Promoting…", () => promote(session))}
              </div>

              {promoted && (
                <Alert tone="success">
                  <AlertTitle>Promoted to Scratch Run #{promoted.scratch_run_id}</AlertTitle>
                  <AlertDescription className="flex flex-col gap-1.5">
                    <a href={scratchHref(projectPath, promoted.scratch_run_id)} className="text-accent underline">
                      Open Scratch Workbench →
                    </a>
                    <div className="flex items-center gap-2">
                      <code className="truncate font-mono text-[11px]">{promoted.jj_bring_back_command}</code>
                      <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        onClick={() => copyWithToast(promoted.jj_bring_back_command, "Copied jj restore command")}
                      >
                        Copy
                      </Button>
                    </div>
                  </AlertDescription>
                </Alert>
              )}

              {outcome && (
                <div className="flex flex-col gap-1.5 rounded-md border p-2.5">
                  <div className="flex items-center gap-2">
                    <span className="text-caption font-semibold">{outcome.title}</span>
                    <Badge size="sm" tone={outcome.passed ? "success" : "danger"}>
                      {outcome.status}
                    </Badge>
                  </div>
                  <BuildLog graph={outcome.graph} log={outcome.log} status={outcome.status} downloadName={`debug-vm-${jobId}.log`} />
                </div>
              )}

              <WorkspaceDiff diff={diff} />
            </div>
          </div>
        )}
      </DialogContent>
    </Dialog>
  );
}

/** What was edited in the VM; `null` before it was asked for. */
function WorkspaceDiff({ diff }: { diff: DebugDiff | null }) {
  return (
    <div className="flex min-h-0 flex-1 flex-col gap-1.5 rounded-md border p-2.5">
      <div className="flex items-center justify-between gap-2">
        <span className="text-caption font-semibold">
          Changed files ({diff?.changes.length ?? 0}
          {diff?.changes_truncated && "+"})
        </span>
        {diff?.diff && (
          <Button size="sm" variant="ghost" onClick={() => copyWithToast(diff.diff, "Copied unified diff")}>
            Copy diff
          </Button>
        )}
      </div>
      {!diff ? (
        <p className="text-caption text-muted-foreground">Click “Refresh Diff” after editing files in the terminal.</p>
      ) : diff.changes.length === 0 ? (
        <p className="text-caption text-muted-foreground">No edits in /workspace yet.</p>
      ) : (
        <>
          {(diff.truncated || diff.changes_truncated) && (
            <p className="text-caption text-muted-foreground">
              This is too large to show whole. New files that a .gitignore lists are left out.
            </p>
          )}
          <ul className="relative flex max-h-64 shrink-0 flex-wrap gap-1.5 overflow-y-auto">
            {diff.changes.map((change) => (
              <li key={change.path}>
                <Badge size="sm" tone={CHANGE_TONES[change.kind]}>
                  <span className="font-mono">
                    <span className="sr-only">{change.kind}: </span>
                    <span aria-hidden>{change.kind[0]} </span>
                    {change.path}
                    {change.type === "symlink" && " (link)"}
                    {change.executable && " (executable)"}
                  </span>
                </Badge>
              </li>
            ))}
          </ul>
          <pre className="max-h-64 overflow-auto rounded-md border bg-card-muted p-2 font-mono text-[11px] whitespace-pre-wrap break-words">
            {diff.diff}
          </pre>
        </>
      )}
    </div>
  );
}
