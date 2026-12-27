"use client";

import * as React from "react";
import {
  type CreatedDebugToken,
  type JobDebugDetails,
  jobDebugInfo,
  mintJobDebugToken,
  revokeJobDebugToken,
} from "$/ci_debug";
import type { BuildGraph } from "$/ci_graph";
import { BuildLog } from "@/components/ci/build-log";
import { errorMessage } from "@/components/problem";
import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  Popover,
  PopoverContent,
  PopoverDescription,
  PopoverHeader,
  PopoverTitle,
  PopoverTrigger,
} from "@/components/ui/popover";
import { Switch } from "@/components/ui/switch";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { copyWithToast } from "@/lib/clipboard";
import { shellWord } from "@/lib/commands";
import { scratchHref } from "@/lib/project-route";

const LazyDebugTerminalPane = React.lazy(() => import("@/components/ci/debug-terminal-pane"));

/** A live debug VM of the user, which can be on another job. */
interface DebugSession {
  session_id: string;
  job_id: number;
  project_path: string;
  mode: "snapshot" | "cold_boot";
  status: "active" | "closing";
  build_dirs: string[];
  checkpoints: string[];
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

const CHANGE_TONE = { added: "success", modified: "warning", removed: "danger" } as const;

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

interface JobDebugControlsProps {
  projectPath: string;
  jobId: number | null | undefined;
  status: string;
}

/**
 * Agent-first failed-build debugging controls shown on failed proposal, trunk, or scratch CI runs to
 * those who may debug them:
 * - "Debug with Agent" popover: mints a job-scoped `shld_` token with 1-click Prompt / CLI / MCP
 *   copy tabs and one-click token revocation.
 * - "Open Debug VM" workbench: lazy-loads Ghostty (`ghostty-web`) connected to `WS .../tty` alongside live diff,
 *   checkpoint/rewind, offline Nix rebuild, and "Promote to Scratch Run".
 */
export function JobDebugControls({ projectPath, jobId, status }: JobDebugControlsProps) {
  const isFailure = status === "failed" || status === "timed_out" || status === "error";
  if (!jobId || !isFailure) return null;
  // The token and the VM belong to one job.
  return <FailedJobControls key={`${projectPath}#${jobId}`} projectPath={projectPath} jobId={jobId} />;
}

function FailedJobControls({ projectPath, jobId }: { projectPath: string; jobId: number }) {
  const [popoverOpen, setPopoverOpen] = React.useState(false);
  const [workbenchOpen, setWorkbenchOpen] = React.useState(false);

  const [info, setInfo] = React.useState<JobDebugDetails | null>(null);
  const [infoError, setInfoError] = React.useState<string | null>(null);

  const [tokenLabel, setTokenLabel] = React.useState("coding-agent");
  const [allowPromote, setAllowPromote] = React.useState(true);
  const [minting, setMinting] = React.useState(false);
  const [minted, setMinted] = React.useState<CreatedDebugToken | null>(null);
  const [copyTab, setCopyTab] = React.useState("prompt");

  const loadInfo = React.useCallback(async () => {
    try {
      const { details } = await jobDebugInfo(projectPath, jobId);
      setInfo(details);
      setInfoError(null);
    } catch (err) {
      setInfoError(errorMessage(err));
    }
  }, [projectPath, jobId]);

  React.useEffect(() => {
    void loadInfo();
  }, [loadInfo, popoverOpen]);

  // Nothing for those who would be refused.
  if (!info) return null;

  const handleMintToken = async () => {
    setMinting(true);
    setInfoError(null);
    try {
      const created = await mintJobDebugToken(
        projectPath,
        jobId,
        tokenLabel.trim() || "coding-agent",
        7200,
        allowPromote,
      );
      setMinted(created);
      await loadInfo();
    } catch (err) {
      setInfoError(errorMessage(err));
    } finally {
      setMinting(false);
    }
  };

  const handleRevokeToken = async (tokenId: string) => {
    try {
      await revokeJobDebugToken(projectPath, jobId, tokenId);
      if (minted?.id === tokenId) {
        setMinted(null);
      }
      await loadInfo();
    } catch (err) {
      setInfoError(errorMessage(err));
    }
  };

  const origin = info.serverOrigin;
  const displayToken = minted?.token ?? "<mint-a-token-above>";
  const projectArg = shellWord(`${origin}/${projectPath}`);
  const promptSnippet = [
    `Debug failed Shelter CI job #${jobId} in project ${projectPath}.`,
    `Server: ${origin}`,
    `Job-scoped debug token (2h, airgapped VM, no secrets): ${displayToken}`,
    ``,
    `1. Inspect failure context: SHELTER_DEBUG_TOKEN=${displayToken} shl ci inspect ${jobId} --project ${projectArg} --json`,
    `2. Start debug VM: SHELTER_DEBUG_TOKEN=${displayToken} shl ci debug start ${jobId} --project ${projectArg} --json`,
    info.effectDryRun
      ? `3. Edit files under /workspace, run the effect there with \`shl ci debug exec <sid> -- <effect_command>\` (the answer of step 2 has it; there is no network), then promote via \`shl ci debug promote <sid>\`, which runs it as a dry run.`
      : `3. Edit files under /workspace, verify offline with \`shl ci debug rebuild <sid>\`, then promote via \`shl ci debug promote <sid>\`.`,
    `Or connect via MCP at ${origin}/api/v1/mcp with Authorization: Bearer ${displayToken}.`,
  ].join("\n");

  const cliSnippet = [
    `export SHELTER_DEBUG_TOKEN="${displayToken}"`,
    `shl ci inspect ${jobId} --project ${projectArg}`,
    `shl ci debug start ${jobId} --project ${projectArg}`,
  ].join("\n");

  const mcpSnippet = JSON.stringify(
    {
      mcpServers: {
        shelter: {
          type: "http",
          url: `${origin}/api/v1/mcp`,
          headers: {
            Authorization: `Bearer ${displayToken}`,
          },
        },
      },
    },
    null,
    2,
  );

  return (
    <div className="flex flex-wrap items-center gap-1.5">
      <Popover open={popoverOpen} onOpenChange={setPopoverOpen}>
        <PopoverTrigger
          render={
            <Button type="button" size="sm" variant="secondary">
              Debug with Agent
            </Button>
          }
        />
        <PopoverContent align="end" className="w-[460px] max-w-[92vw]">
          <PopoverHeader>
            <PopoverTitle>Debug CI job #{jobId} with an Agent</PopoverTitle>
            <PopoverDescription>
              Mint a job-scoped <code className="font-mono">shld_</code> token for an airgapped,
              secret-free debug VM.
            </PopoverDescription>
          </PopoverHeader>

          {infoError && (
            <Alert tone="danger">
              <AlertDescription>{infoError}</AlertDescription>
            </Alert>
          )}

          <div className="flex flex-col gap-3">
            <div className="flex flex-wrap items-center gap-1.5">
              {info.vmUnavailable === null && (
                <Badge size="sm" tone={info.snapshotAvailable ? "success" : "neutral"}>
                  {info.snapshotAvailable ? "Instant snapshot ready" : "Boots from the commit"}
                </Badge>
              )}
              <Badge size="sm" tone="outline">
                Network: none
              </Badge>
              {info.effectDryRun && (
                <Badge size="sm" tone="warning">
                  Effect dry-run only
                </Badge>
              )}
            </div>

            {info.vmUnavailable !== null && (
              <p className="text-caption text-muted-foreground">
                {info.vmUnavailable}. A token still reads the log and the failed derivations.
              </p>
            )}

            {info.buildDirs.length > 0 && (
              <div className="rounded-md border bg-card-muted px-2.5 py-1.5">
                <p className="text-caption font-semibold text-foreground">
                  Preserved build dirs ({info.buildDirs.length})
                </p>
                <ul className="mt-1 space-y-0.5 font-mono text-[11px] text-muted-foreground">
                  {info.buildDirs.map((dir) => (
                    <li key={dir} className="truncate">
                      {dir}
                    </li>
                  ))}
                </ul>
              </div>
            )}

            <div className="grid gap-2 rounded-md border p-2.5">
              <div className="flex items-center gap-2">
                <Input
                  value={tokenLabel}
                  onChange={(e) => setTokenLabel(e.target.value)}
                  aria-label="Name of the token"
                  placeholder="Agent label (e.g. claude-code)"
                  className="h-8 text-caption"
                />
                <Button
                  type="button"
                  size="sm"
                  disabled={minting}
                  onClick={() => void handleMintToken()}
                >
                  {minting ? "Minting…" : "Mint 2h token"}
                </Button>
              </div>
              <label className="flex items-center justify-between gap-2 text-caption text-muted-foreground">
                <span>Allow promoting /workspace fixes to a Scratch Run</span>
                <Switch checked={allowPromote} onCheckedChange={setAllowPromote} />
              </label>
            </div>

            {minted && (
              <Alert tone="success">
                <AlertTitle>Token minted (shown once)</AlertTitle>
                <AlertDescription className="flex items-center justify-between gap-2">
                  <code className="truncate font-mono text-[11px]">{minted.token}</code>
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    onClick={() => copyWithToast(minted.token, "Copied shld_ token")}
                  >
                    Copy
                  </Button>
                </AlertDescription>
              </Alert>
            )}

            <Tabs value={copyTab} onValueChange={setCopyTab} className="gap-2">
              <div className="flex items-center justify-between gap-2">
                <TabsList variant="segmented">
                  <TabsTrigger value="prompt">Prompt</TabsTrigger>
                  <TabsTrigger value="cli">CLI</TabsTrigger>
                  <TabsTrigger value="mcp">MCP</TabsTrigger>
                </TabsList>
                <Button
                  type="button"
                  size="sm"
                  variant="secondary"
                  onClick={() =>
                    copyWithToast(
                      copyTab === "prompt"
                        ? promptSnippet
                        : copyTab === "cli"
                          ? cliSnippet
                          : mcpSnippet,
                      `Copied ${copyTab === "prompt" ? "the prompt" : `the ${copyTab.toUpperCase()} snippet`}`,
                    )
                  }
                >
                  Copy {copyTab === "prompt" ? "prompt" : copyTab.toUpperCase()}
                </Button>
              </div>
              <TabsContent value="prompt">
                <pre className="max-h-40 overflow-auto rounded-md border bg-card-muted p-2 font-mono text-[11px] whitespace-pre-wrap break-all">
                  {promptSnippet}
                </pre>
              </TabsContent>
              <TabsContent value="cli">
                <pre className="max-h-40 overflow-auto rounded-md border bg-card-muted p-2 font-mono text-[11px] whitespace-pre-wrap break-all">
                  {cliSnippet}
                </pre>
              </TabsContent>
              <TabsContent value="mcp">
                <pre className="max-h-40 overflow-auto rounded-md border bg-card-muted p-2 font-mono text-[11px] whitespace-pre-wrap break-all">
                  {mcpSnippet}
                </pre>
              </TabsContent>
            </Tabs>

            {info.activeTokens.length > 0 && (
              <div className="flex flex-col gap-1.5">
                <p className="text-caption font-semibold text-foreground">
                  Active job tokens ({info.activeTokens.length})
                </p>
                <ul className="divide-y divide-border rounded-md border">
                  {info.activeTokens.map((tok) => (
                    <li
                      key={tok.id}
                      className="flex items-center justify-between gap-2 px-2.5 py-1.5 text-caption"
                    >
                      <div className="min-w-0">
                        <span className="font-mono font-medium text-foreground">
                          {tok.label || tok.id}
                        </span>
                        <span className="ms-1.5 text-muted-foreground">
                          <Time value={tok.expiresAt} prefix="expires" />
                        </span>
                      </div>
                      <Button
                        type="button"
                        size="sm"
                        variant="destructive"
                        onClick={() => void handleRevokeToken(tok.id)}
                      >
                        Revoke
                      </Button>
                    </li>
                  ))}
                </ul>
              </div>
            )}
          </div>
        </PopoverContent>
      </Popover>

      {info.vmUnavailable === null && (
        <>
          <Button type="button" size="sm" variant="secondary" onClick={() => setWorkbenchOpen(true)}>
            Open Debug VM
          </Button>
          <DebugWorkbench
            projectPath={projectPath}
            jobId={jobId}
            open={workbenchOpen}
            onOpenChange={setWorkbenchOpen}
          />
        </>
      )}
    </div>
  );
}

/** The debug VM of a job: a terminal beside what changed, rebuilds, and the way to a scratch run. */
function DebugWorkbench({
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

  const [busy, setBusy] = React.useState<"stop" | "checkpoint" | "reset" | "diff" | "rebuild" | "effect" | "promote" | null>(null);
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

  const act = async (action: NonNullable<typeof busy>, work: () => Promise<void>) => {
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
          <Alert tone="danger">
            <AlertTitle>Could not open debug VM</AlertTitle>
            <AlertDescription>{startError}</AlertDescription>
          </Alert>
        )}
        {actionError && (
          <Alert tone="danger">
            <AlertDescription>{actionError}</AlertDescription>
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
                <Button
                  type="button"
                  size="sm"
                  variant="secondary"
                  disabled={busy !== null}
                  onClick={() =>
                    void act("checkpoint", async () => {
                      const { checkpoints } = await debugApi<{ checkpoints: string[] }>(
                        "POST",
                        `${sessionUrl(session)}/checkpoint`,
                        {},
                      );
                      setSession({ ...session, checkpoints });
                    })
                  }
                >
                  {busy === "checkpoint" ? "Saving…" : "Checkpoint"}
                </Button>
                <Button
                  type="button"
                  size="sm"
                  variant="secondary"
                  disabled={busy !== null}
                  onClick={() => void reset(session, null)}
                >
                  {busy === "reset" ? "Rewinding…" : "Rewind"}
                </Button>
                <Button
                  type="button"
                  size="sm"
                  variant="destructive"
                  disabled={busy !== null}
                  onClick={() =>
                    void act("stop", async () => {
                      await debugApi("DELETE", sessionUrl(session));
                      attach(null);
                    })
                  }
                >
                  {busy === "stop" ? "Stopping…" : "Stop VM"}
                </Button>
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
                  <LazyDebugTerminalPane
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
                <Button
                  type="button"
                  size="sm"
                  variant="secondary"
                  disabled={busy !== null}
                  onClick={() => void act("diff", () => loadDiff(session))}
                >
                  {busy === "diff" ? "Diffing…" : "Refresh Diff"}
                </Button>
                <Button type="button" size="sm" disabled={busy !== null} onClick={() => void rebuild(session)}>
                  {busy === "rebuild" ? "Rebuilding…" : "Run Offline Rebuild"}
                </Button>
                {session.effect_command.length > 0 && (
                  <Button type="button" size="sm" disabled={busy !== null} onClick={() => void runEffect(session)}>
                    {busy === "effect" ? "Running…" : "Run Effect"}
                  </Button>
                )}
                <Button
                  type="button"
                  size="sm"
                  variant="secondary"
                  disabled={busy !== null}
                  onClick={() =>
                    void act("promote", async () => {
                      setPromoted(await debugApi<DebugPromotion>("POST", `${sessionUrl(session)}/promote`, {}));
                    })
                  }
                >
                  {busy === "promote" ? "Promoting…" : "Promote to Scratch Run"}
                </Button>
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
                  <BuildLog graph={outcome.graph} log={outcome.log} downloadName={`debug-vm-${jobId}.log`} />
                </div>
              )}

              <div className="flex min-h-0 flex-1 flex-col gap-1.5 rounded-md border p-2.5">
                <div className="flex items-center justify-between gap-2">
                  <span className="text-caption font-semibold">
                    Changed files ({diff?.changes.length ?? 0}
                    {diff?.changes_truncated && "+"})
                  </span>
                  {diff?.diff && (
                    <Button
                      type="button"
                      size="sm"
                      variant="ghost"
                      onClick={() => copyWithToast(diff.diff, "Copied unified diff")}
                    >
                      Copy diff
                    </Button>
                  )}
                </div>
                {!diff ? (
                  <p className="text-caption text-muted-foreground">
                    Click “Refresh Diff” after editing files in the terminal.
                  </p>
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
                          <Badge size="sm" tone={CHANGE_TONE[change.kind]}>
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
            </div>
          </div>
        )}
      </DialogContent>
    </Dialog>
  );
}
