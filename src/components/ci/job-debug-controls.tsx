"use client";

import * as React from "react";
import {
  type CreatedDebugToken,
  type JobDebugInfo,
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
import { scratchHref } from "@/lib/project-route";

const LazyDebugTerminalPane = React.lazy(() => import("@/components/ci/debug-terminal-pane"));

interface DebugSessionResponse {
  session_id: string;
  job_id: number;
  project_path: string;
  mode: string;
  failed_drvs: string[];
  build_dirs: string[];
  workspace: string;
  effect_dry_run: boolean;
  expires_at: string;
}

interface DebugDiffResponse {
  diff: string;
  truncated: boolean;
  changes: Array<{ path: string; kind: string }>;
}

interface DebugRebuildResponse {
  passed: boolean;
  status: string;
  log: string;
  graph: BuildGraph | null;
  failed_drvs: string[];
}

interface DebugPromoteResponse {
  scratch_run_id: number;
  job_id: number | null;
  commit_id: string;
  url: string;
  jj_bring_back_command: string;
}

/**
 * Agent-first failed-build debugging controls shown on failed proposal, trunk, or scratch CI runs:
 * - "Debug with Agent" popover: mints a job-scoped `shld_` token with 1-click Prompt / CLI / MCP
 *   copy tabs and one-click token revocation.
 * - "Open Debug VM" workbench: lazy-loads Ghostty (`ghostty-web`) connected to `WS .../tty` alongside live diff,
 *   checkpoint/rewind, offline Nix rebuild, and "Promote to Scratch Run".
 */
export function JobDebugControls({
  projectPath,
  jobId,
  status,
}: {
  projectPath: string;
  jobId: number | null | undefined;
  status: string;
}) {
  const isFailure = status === "failed" || status === "timed_out" || status === "error";
  const [popoverOpen, setPopoverOpen] = React.useState(false);
  const [workbenchOpen, setWorkbenchOpen] = React.useState(false);

  const [info, setInfo] = React.useState<JobDebugInfo | null>(null);
  const [infoError, setInfoError] = React.useState<string | null>(null);
  const [loadingInfo, setLoadingInfo] = React.useState(false);

  const [tokenLabel, setTokenLabel] = React.useState("coding-agent");
  const [allowPromote, setAllowPromote] = React.useState(true);
  const [minting, setMinting] = React.useState(false);
  const [minted, setMinted] = React.useState<CreatedDebugToken | null>(null);
  const [copyTab, setCopyTab] = React.useState("prompt");

  const [session, setSession] = React.useState<DebugSessionResponse | null>(null);
  const [sessionLoading, setSessionLoading] = React.useState(false);
  const [sessionError, setSessionError] = React.useState<string | null>(null);
  const [selectedDrvEnv, setSelectedDrvEnv] = React.useState<string>("");

  const [diff, setDiff] = React.useState<DebugDiffResponse | null>(null);
  const [diffLoading, setDiffLoading] = React.useState(false);
  const [rebuilding, setRebuilding] = React.useState(false);
  const [rebuildResult, setRebuildResult] = React.useState<DebugRebuildResponse | null>(null);
  const [checkpoints, setCheckpoints] = React.useState<string[]>([]);
  const [promoting, setPromoting] = React.useState(false);
  const [promoted, setPromoted] = React.useState<DebugPromoteResponse | null>(null);
  const [actionError, setActionError] = React.useState<string | null>(null);

  const loadInfo = React.useCallback(async () => {
    if (!jobId) return;
    setLoadingInfo(true);
    setInfoError(null);
    try {
      const next = await jobDebugInfo(projectPath, jobId);
      setInfo(next);
    } catch (err) {
      setInfoError(errorMessage(err));
    } finally {
      setLoadingInfo(false);
    }
  }, [projectPath, jobId]);

  React.useEffect(() => {
    if ((popoverOpen || workbenchOpen) && jobId) {
      void loadInfo();
    }
  }, [popoverOpen, workbenchOpen, jobId, loadInfo]);

  if (!jobId || !isFailure) {
    return null;
  }

  const baseApi = `/api/v1/projects/${projectPath}/ci/jobs/${jobId}`;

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

  const startSession = async () => {
    setSessionLoading(true);
    setSessionError(null);
    setActionError(null);
    setDiff(null);
    setRebuildResult(null);
    setPromoted(null);
    setCheckpoints([]);
    try {
      const resp = await fetch(`${baseApi}/debug-sessions`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: "{}",
      });
      const data = await resp.json();
      if (!resp.ok) {
        throw new Error(data?.message ?? `HTTP ${resp.status}`);
      }
      const started = data as DebugSessionResponse;
      setSession(started);
      setSelectedDrvEnv("");
    } catch (err) {
      setSessionError(errorMessage(err));
    } finally {
      setSessionLoading(false);
    }
  };

  const stopSession = async () => {
    if (!session) return;
    try {
      await fetch(`${baseApi}/debug-sessions/${encodeURIComponent(session.session_id)}`, {
        method: "DELETE",
      });
    } finally {
      setSession(null);
      setCheckpoints([]);
    }
  };

  const refreshDiff = async () => {
    if (!session) return;
    setDiffLoading(true);
    setActionError(null);
    try {
      const resp = await fetch(
        `${baseApi}/debug-sessions/${encodeURIComponent(session.session_id)}/diff`,
      );
      const data = await resp.json();
      if (!resp.ok) throw new Error(data?.message ?? `HTTP ${resp.status}`);
      setDiff(data as DebugDiffResponse);
    } catch (err) {
      setActionError(errorMessage(err));
    } finally {
      setDiffLoading(false);
    }
  };

  const runRebuild = async () => {
    if (!session) return;
    setRebuilding(true);
    setActionError(null);
    try {
      const resp = await fetch(
        `${baseApi}/debug-sessions/${encodeURIComponent(session.session_id)}/rebuild`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ targets: [] }),
        },
      );
      const data = await resp.json();
      if (!resp.ok) throw new Error(data?.message ?? `HTTP ${resp.status}`);
      setRebuildResult(data as DebugRebuildResponse);
    } catch (err) {
      setActionError(errorMessage(err));
    } finally {
      setRebuilding(false);
    }
  };

  const saveCheckpoint = async () => {
    if (!session) return;
    setActionError(null);
    try {
      const resp = await fetch(
        `${baseApi}/debug-sessions/${encodeURIComponent(session.session_id)}/checkpoint`,
        { method: "POST", headers: { "Content-Type": "application/json" }, body: "{}" },
      );
      const data = await resp.json();
      if (!resp.ok) throw new Error(data?.message ?? `HTTP ${resp.status}`);
      setCheckpoints((data.checkpoints as string[]) ?? []);
    } catch (err) {
      setActionError(errorMessage(err));
    }
  };

  const resetTo = async (checkpointId?: string) => {
    if (!session) return;
    setActionError(null);
    try {
      const resp = await fetch(
        `${baseApi}/debug-sessions/${encodeURIComponent(session.session_id)}/reset`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ checkpoint_id: checkpointId ?? null }),
        },
      );
      const data = await resp.json();
      if (!resp.ok) throw new Error(data?.message ?? `HTTP ${resp.status}`);
      await refreshDiff();
    } catch (err) {
      setActionError(errorMessage(err));
    }
  };

  const promoteToScratch = async () => {
    if (!session) return;
    setPromoting(true);
    setActionError(null);
    try {
      const resp = await fetch(
        `${baseApi}/debug-sessions/${encodeURIComponent(session.session_id)}/promote`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({}),
        },
      );
      const data = await resp.json();
      if (!resp.ok) throw new Error(data?.message ?? `HTTP ${resp.status}`);
      setPromoted(data as DebugPromoteResponse);
    } catch (err) {
      setActionError(errorMessage(err));
    } finally {
      setPromoting(false);
    }
  };

  const origin =
    info?.serverOrigin || (typeof window !== "undefined" ? window.location.origin : "");
  const displayToken = minted?.token ?? "<mint-a-token-above>";
  const promptSnippet = [
    `Debug failed Shelter CI job #${jobId} in project ${projectPath}.`,
    `Server: ${origin}`,
    `Job-scoped debug token (2h, airgapped VM, no secrets): ${displayToken}`,
    ``,
    `1. Inspect failure context: SHELTER_DEBUG_TOKEN=${displayToken} shl ci inspect ${jobId} --project ${origin}/${projectPath} --json`,
    `2. Start debug VM: SHELTER_DEBUG_TOKEN=${displayToken} shl ci debug start ${jobId} --project ${origin}/${projectPath} --json`,
    `3. Edit files under /workspace, verify offline with \`shl ci debug rebuild <sid>\`, then promote via \`shl ci debug promote <sid>\`.`,
    `Or connect via MCP at ${origin}/api/v1/mcp with Authorization: Bearer ${displayToken}.`,
  ].join("\n");

  const cliSnippet = [
    `export SHELTER_DEBUG_TOKEN="${displayToken}"`,
    `shl ci inspect ${jobId} --project ${origin}/${projectPath}`,
    `shl ci debug start ${jobId} --project ${origin}/${projectPath}`,
  ].join("\n");

  const mcpSnippet = JSON.stringify(
    {
      mcpServers: {
        shelter: {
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

          {loadingInfo && !info && (
            <p className="text-caption text-muted-foreground">Loading debug status…</p>
          )}
          {infoError && (
            <Alert tone="danger">
              <AlertDescription>{infoError}</AlertDescription>
            </Alert>
          )}

          {info && (
            <div className="flex flex-col gap-3">
              <div className="flex flex-wrap items-center gap-1.5">
                <Badge size="sm" tone={info.snapshotAvailable ? "success" : "neutral"}>
                  {info.snapshotAvailable ? "Instant snapshot ready" : "Cold-boot fallback"}
                </Badge>
                <Badge size="sm" tone="outline">
                  Network: none
                </Badge>
                {info.effectDryRun && (
                  <Badge size="sm" tone="warning">
                    Effect dry-run only
                  </Badge>
                )}
              </div>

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

              {info.canDebug ? (
                <>
                  <div className="grid gap-2 rounded-md border p-2.5">
                    <div className="flex items-center gap-2">
                      <Input
                        value={tokenLabel}
                        onChange={(e) => setTokenLabel(e.target.value)}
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
                            `Copied ${copyTab.toUpperCase()} snippet`,
                          )
                        }
                      >
                        Copy {copyTab.toUpperCase()}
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
                </>
              ) : (
                <p className="text-caption text-muted-foreground">
                  Collaborator access (or scratch run ownership) is required to mint debug tokens.
                </p>
              )}
            </div>
          )}
        </PopoverContent>
      </Popover>

      <Button
        type="button"
        size="sm"
        variant="secondary"
        onClick={() => {
          setWorkbenchOpen(true);
          if (!session && !sessionLoading) {
            void startSession();
          }
        }}
      >
        Open Debug VM
      </Button>

      <Dialog
        open={workbenchOpen}
        onOpenChange={(open) => {
          setWorkbenchOpen(open);
        }}
      >
        <DialogContent className="flex max-h-[90vh] w-[95vw] max-w-6xl flex-col gap-3 overflow-hidden">
          <DialogHeader>
            <DialogTitle className="flex flex-wrap items-center gap-2">
              <span>Debug VM · Job #{jobId}</span>
              {session && (
                <>
                  <Badge size="sm" tone={session.mode === "snapshot" ? "success" : "neutral"}>
                    {session.mode}
                  </Badge>
                  <Badge size="sm" tone="outline">
                    Airgapped
                  </Badge>
                </>
              )}
            </DialogTitle>
            <DialogDescription>
              Read-only <code className="font-mono">/source</code> · writable{" "}
              <code className="font-mono">/workspace</code> · zero network or live secrets.
            </DialogDescription>
          </DialogHeader>

          {sessionError && (
            <Alert tone="danger">
              <AlertTitle>Could not open debug VM</AlertTitle>
              <AlertDescription>{sessionError}</AlertDescription>
            </Alert>
          )}
          {actionError && (
            <Alert tone="danger">
              <AlertDescription>{actionError}</AlertDescription>
            </Alert>
          )}

          {sessionLoading && !session && (
            <div className="flex items-center gap-2 py-8 text-label text-muted-foreground">
              <BadgeDot pulse />
              <span>Starting airgapped debug VM…</span>
            </div>
          )}

          {session && (
            <div className="grid min-h-0 flex-1 grid-cols-1 gap-3 overflow-hidden lg:grid-cols-12">
              <div className="flex min-h-0 flex-col gap-2 lg:col-span-7">
                <div className="flex flex-wrap items-center gap-2">
                  <Label htmlFor="debug-drv-env" className="text-caption text-muted-foreground">
                    Environment
                  </Label>
                  <select
                    id="debug-drv-env"
                    value={selectedDrvEnv}
                    onChange={(e) => setSelectedDrvEnv(e.target.value)}
                    className="h-8 rounded-md border bg-background px-2 font-mono text-caption text-foreground"
                  >
                    <option value="">/workspace (repo checkout)</option>
                    {session.build_dirs.map((dir) => (
                      <option key={dir} value={dir}>
                        {dir} (failed drv env)
                      </option>
                    ))}
                  </select>
                  <div className="flex-1" />
                  <Button type="button" size="sm" variant="secondary" onClick={() => void saveCheckpoint()}>
                    Checkpoint
                  </Button>
                  <Button type="button" size="sm" variant="secondary" onClick={() => void resetTo()}>
                    Rewind
                  </Button>
                  <Button type="button" size="sm" variant="destructive" onClick={() => void stopSession()}>
                    Stop VM
                  </Button>
                </div>

                {checkpoints.length > 0 && (
                  <div className="flex flex-wrap items-center gap-1.5 text-caption text-muted-foreground">
                    <span>Checkpoints:</span>
                    {checkpoints.map((cp) => (
                      <Button
                        key={cp}
                        type="button"
                        size="sm"
                        variant="ghost"
                        onClick={() => void resetTo(cp)}
                      >
                        Reset to {cp}
                      </Button>
                    ))}
                  </div>
                )}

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
                    drvEnv={selectedDrvEnv || null}
                  />
                </React.Suspense>
              </div>

              <div className="flex min-h-0 flex-col gap-3 overflow-y-auto lg:col-span-5">
                <div className="flex flex-wrap items-center gap-2">
                  <Button
                    type="button"
                    size="sm"
                    variant="secondary"
                    disabled={diffLoading}
                    onClick={() => void refreshDiff()}
                  >
                    {diffLoading ? "Diffing…" : "Refresh Diff"}
                  </Button>
                  <Button
                    type="button"
                    size="sm"
                    disabled={rebuilding}
                    onClick={() => void runRebuild()}
                  >
                    {rebuilding ? "Rebuilding…" : "Run Offline Rebuild"}
                  </Button>
                  <Button
                    type="button"
                    size="sm"
                    variant="secondary"
                    disabled={promoting}
                    onClick={() => void promoteToScratch()}
                  >
                    {promoting ? "Promoting…" : "Promote to Scratch Run"}
                  </Button>
                </div>

                {promoted && (
                  <Alert tone="success">
                    <AlertTitle>Promoted to Scratch Run #{promoted.scratch_run_id}</AlertTitle>
                    <AlertDescription className="flex flex-col gap-1.5">
                      <a
                        href={scratchHref(projectPath, promoted.scratch_run_id)}
                        className="text-accent underline"
                      >
                        Open Scratch Workbench →
                      </a>
                      <div className="flex items-center gap-2">
                        <code className="truncate font-mono text-[11px]">
                          {promoted.jj_bring_back_command}
                        </code>
                        <Button
                          type="button"
                          size="sm"
                          variant="ghost"
                          onClick={() =>
                            copyWithToast(promoted.jj_bring_back_command, "Copied jj restore command")
                          }
                        >
                          Copy
                        </Button>
                      </div>
                    </AlertDescription>
                  </Alert>
                )}

                {rebuildResult && (
                  <div className="flex flex-col gap-1.5 rounded-md border p-2.5">
                    <div className="flex items-center gap-2">
                      <span className="text-caption font-semibold">Offline Rebuild</span>
                      <Badge size="sm" tone={rebuildResult.passed ? "success" : "danger"}>
                        {rebuildResult.status}
                      </Badge>
                    </div>
                    <BuildLog
                      graph={rebuildResult.graph}
                      log={rebuildResult.log}
                      downloadName={`debug-rebuild-${jobId}.log`}
                    />
                  </div>
                )}

                <div className="flex min-h-0 flex-1 flex-col gap-1.5 rounded-md border p-2.5">
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-caption font-semibold">
                      Changed files ({diff?.changes.length ?? 0})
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
                  {diff ? (
                    diff.changes.length === 0 ? (
                      <p className="text-caption text-muted-foreground">
                        No edits in /workspace yet.
                      </p>
                    ) : (
                      <>
                        <ul className="flex flex-wrap gap-1.5">
                          {diff.changes.map((c) => (
                            <li key={c.path}>
                              <Badge
                                size="sm"
                                tone={
                                  c.kind === "added"
                                    ? "success"
                                    : c.kind === "removed"
                                      ? "danger"
                                      : "warning"
                                }
                              >
                                <span className="font-mono">
                                  {c.kind[0]} {c.path}
                                </span>
                              </Badge>
                            </li>
                          ))}
                        </ul>
                        <pre className="max-h-64 overflow-auto rounded-md border bg-card-muted p-2 font-mono text-[11px] whitespace-pre-wrap break-words">
                          {diff.diff}
                        </pre>
                      </>
                    )
                  ) : (
                    <p className="text-caption text-muted-foreground">
                      Click “Refresh Diff” after editing files in the terminal.
                    </p>
                  )}
                </div>
              </div>
            </div>
          )}
        </DialogContent>
      </Dialog>
    </div>
  );
}
