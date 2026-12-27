"use client";

import * as React from "react";
import { navigate } from "@treatjs/client";
import {
  type ScratchRunWorkbench,
  editAndRerunScratch,
  promoteScratchToProposal,
  readScratchFile,
  scratchRunWorkbench,
} from "$/ci_scratch";
import { BuildLog } from "@/components/ci/build-log";
import { JobDebugControls } from "@/components/ci/job-debug-controls";
import { errorMessage } from "@/components/problem";
import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { copyWithToast } from "@/lib/clipboard";
import { shortId } from "@/lib/format";
import { projectHref, proposalHref, scratchHref } from "@/lib/project-route";

const POLL_MS = 3_000;

function statusTone(status: string): "neutral" | "accent" | "success" | "warning" | "danger" | "outline" {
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
 * Dedicated split-pane Scratch Run workbench (`/[owner]/[project]/scratch/[id]`): edit files on
 * top of a hidden scratch commit, re-run checks or dry-run effects, inspect recorded dry-run HTTP
 * requests, copy the `jj` bring-back command, or promote a passing run straight to a Proposal.
 */
export function ScratchWorkbench({ path, scratchId }: { path: string; scratchId: number }) {
  const [workbench, setWorkbench] = React.useState<ScratchRunWorkbench | null>(null);
  const [loadError, setLoadError] = React.useState<string | null>(null);

  const [filePath, setFilePath] = React.useState("flake.nix");
  const [content, setContent] = React.useState("");
  const [loadingFile, setLoadingFile] = React.useState(false);
  const [fileError, setFileError] = React.useState<string | null>(null);
  const [runEffects, setRunEffects] = React.useState(false);
  const [submitting, setSubmitting] = React.useState(false);
  const [submitError, setSubmitError] = React.useState<string | null>(null);

  const [promoteOpen, setPromoteOpen] = React.useState(false);
  const [proposalTitle, setProposalTitle] = React.useState("");
  const [proposalBody, setProposalBody] = React.useState("");
  const [promoting, setPromoting] = React.useState(false);
  const [promoteError, setPromoteError] = React.useState<string | null>(null);

  const initializedRef = React.useRef(false);

  const loadFile = React.useCallback(
    async (target: string) => {
      const trimmed = target.trim();
      if (!trimmed) return;
      setLoadingFile(true);
      setFileError(null);
      try {
        const text = await readScratchFile(path, scratchId, trimmed);
        setContent(text);
      } catch (err) {
        setContent("");
        setFileError(errorMessage(err));
      } finally {
        setLoadingFile(false);
      }
    },
    [path, scratchId],
  );

  React.useEffect(() => {
    initializedRef.current = false;
    setWorkbench(null);
    setLoadError(null);
    let active = true;
    let timer: number | undefined;

    const refresh = () => {
      scratchRunWorkbench(path, scratchId).then(
        (data) => {
          if (!active) return;
          setWorkbench(data);
          setLoadError(null);
          if (!initializedRef.current) {
            initializedRef.current = true;
            setRunEffects(data.run.runEffects);
            const initialFile = data.files[0] ?? "flake.nix";
            setFilePath(initialFile);
            setProposalTitle(`Scratch #${data.run.id} (${shortId(data.run.changeId)})`);
            void loadFile(initialFile);
          }
          if (data.run.status === "queued" || data.run.status === "running") {
            timer = window.setTimeout(refresh, POLL_MS);
          }
        },
        (err) => {
          if (active) setLoadError(errorMessage(err));
        },
      );
    };

    refresh();
    return () => {
      active = false;
      window.clearTimeout(timer);
    };
  }, [path, scratchId, loadFile]);

  const handleRerun = async (event: React.FormEvent) => {
    event.preventDefault();
    if (!workbench || !workbench.isOwner) return;
    const trimmed = filePath.trim();
    if (!trimmed) return;
    setSubmitting(true);
    setSubmitError(null);
    try {
      const next = await editAndRerunScratch(path, scratchId, {
        filePath: trimmed,
        content,
        runEffects,
      });
      void navigate(scratchHref(path, next.id));
    } catch (err) {
      setSubmitError(errorMessage(err));
    } finally {
      setSubmitting(false);
    }
  };

  const handlePromote = async (event: React.FormEvent) => {
    event.preventDefault();
    if (!workbench || !workbench.isOwner) return;
    setPromoting(true);
    setPromoteError(null);
    try {
      const number = await promoteScratchToProposal(path, scratchId, proposalTitle.trim(), proposalBody.trim());
      void navigate(proposalHref(path, number));
    } catch (err) {
      setPromoteError(errorMessage(err));
    } finally {
      setPromoting(false);
    }
  };

  if (loadError) {
    return (
      <Alert tone="danger">
        <AlertTitle>Could not load scratch run #{scratchId}</AlertTitle>
        <AlertDescription>{loadError}</AlertDescription>
      </Alert>
    );
  }

  if (!workbench) {
    return <p className="text-label text-muted-foreground">Loading scratch run #{scratchId}…</p>;
  }

  const { run, isOwner, files, history } = workbench;
  const activeRun = run.status === "queued" || run.status === "running";

  return (
    <div className="flex min-w-0 flex-col gap-4">
      <header className="flex min-w-0 flex-wrap items-start gap-3">
        <div className="flex min-w-0 flex-1 flex-col gap-1">
          <div className="flex flex-wrap items-center gap-2">
            <h1 className="font-display text-lead text-foreground">Scratch run #{run.id}</h1>
            <Badge tone={statusTone(run.status)} size="sm">
              {activeRun && <BadgeDot pulse />}
              {run.status}
            </Badge>
            {run.runEffects && (
              <Badge tone="accent" size="sm">
                dry-run effects
              </Badge>
            )}
          </div>
          <p className="flex flex-wrap items-center gap-x-1.5 text-caption text-muted-foreground">
            <span>hidden commit</span>
            <span className="font-mono text-foreground">{shortId(run.commitId)}</span>
            <span>· change</span>
            <span className="font-mono text-foreground">{shortId(run.changeId)}</span>
            <span>·</span>
            <Time value={run.createdAt} prefix="started" />
            <span>·</span>
            <Time value={run.expiresAt} prefix="expires" />
          </p>
        </div>

        <div className="flex shrink-0 flex-wrap items-center gap-2">
          <JobDebugControls projectPath={path} jobId={run.jobId} status={run.status} />
          <Button
            type="button"
            variant="secondary"
            onClick={() => copyWithToast(run.jjBringBackCommand, "Copied jj restore command")}
          >
            Copy jj restore
          </Button>
          {isOwner && (
            <Button
              type="button"
              variant={run.status === "passed" ? "primary" : "secondary"}
              onClick={() => setPromoteOpen((open) => !open)}
            >
              Promote to proposal
            </Button>
          )}
          <Button variant="ghost" render={<a href={projectHref(path, "/flake")} />}>
            Back to Flake
          </Button>
        </div>
      </header>

      {promoteOpen && isOwner && (
        <Card className="min-w-0 gap-3">
          <div className="flex items-center justify-between gap-2">
            <h2 className="text-label font-bold text-foreground">Promote scratch commit to a Proposal</h2>
            <Button type="button" size="sm" variant="ghost" onClick={() => setPromoteOpen(false)}>
              Cancel
            </Button>
          </div>
          <form onSubmit={handlePromote} className="flex flex-col gap-2.5">
            <div className="flex flex-col gap-1">
              <Label htmlFor="scratch-proposal-title">Proposal title</Label>
              <Input
                id="scratch-proposal-title"
                value={proposalTitle}
                onChange={(event) => setProposalTitle(event.target.value)}
                required
              />
            </div>
            <div className="flex flex-col gap-1">
              <Label htmlFor="scratch-proposal-body">Description (optional)</Label>
              <Textarea
                id="scratch-proposal-body"
                rows={3}
                value={proposalBody}
                onChange={(event) => setProposalBody(event.target.value)}
                placeholder="Summarize what this verified scratch change fixes…"
              />
            </div>
            {promoteError && (
              <Alert tone="danger">
                <AlertDescription>{promoteError}</AlertDescription>
              </Alert>
            )}
            <div className="flex items-center gap-2">
              <Button type="submit" disabled={promoting || !proposalTitle.trim()}>
                {promoting ? "Creating proposal…" : "Create proposal from scratch commit"}
              </Button>
            </div>
          </form>
        </Card>
      )}

      <div className="grid min-w-0 gap-4 lg:grid-cols-2 lg:items-start">
        <Card className="min-w-0 gap-3">
          <div className="flex flex-wrap items-center gap-2">
            <h2 className="text-label font-bold text-foreground">Edit &amp; run again</h2>
            {!isOwner && (
              <Badge tone="outline" size="sm">
                Read-only (owner only)
              </Badge>
            )}
          </div>

          <form onSubmit={handleRerun} className="flex min-w-0 flex-col gap-2.5">
            <div className="flex flex-wrap items-center gap-2">
              {files.length > 0 && (
                <select
                  aria-label="Choose a file in this scratch commit"
                  value={files.includes(filePath) ? filePath : ""}
                  onChange={(event) => {
                    const next = event.target.value;
                    if (next) {
                      setFilePath(next);
                      void loadFile(next);
                    }
                  }}
                  className="rounded-md border border-border bg-background px-2.5 py-1.5 font-mono text-caption text-foreground"
                >
                  {!files.includes(filePath) && <option value="">Custom path…</option>}
                  {files.map((item) => (
                    <option key={item} value={item}>
                      {item}
                    </option>
                  ))}
                </select>
              )}
              <Input
                aria-label="File path"
                value={filePath}
                onChange={(event) => setFilePath(event.target.value)}
                placeholder="flake.nix"
                className="min-w-40 flex-1 font-mono text-caption"
              />
              <Button
                type="button"
                size="sm"
                variant="secondary"
                disabled={loadingFile}
                onClick={() => void loadFile(filePath)}
              >
                {loadingFile ? "Loading…" : "Load"}
              </Button>
            </div>

            {fileError && (
              <p className="text-caption text-muted-foreground">
                {fileError} (Saving will create or overwrite <span className="font-mono">{filePath}</span>.)
              </p>
            )}

            <Textarea
              aria-label="File contents"
              value={content}
              onChange={(event) => setContent(event.target.value)}
              readOnly={!isOwner}
              rows={20}
              className="font-mono text-[13px]/[20px]"
              spellCheck={false}
            />

            {submitError && (
              <Alert tone="danger">
                <AlertDescription>{submitError}</AlertDescription>
              </Alert>
            )}

            <div className="flex flex-wrap items-center justify-between gap-2">
              <label className="flex items-center gap-2 text-caption text-foreground">
                <Switch checked={runEffects} onCheckedChange={setRunEffects} disabled={!isOwner} />
                <span>Include dry-run effects</span>
              </label>
              <Button type="submit" disabled={!isOwner || submitting || !filePath.trim()}>
                {submitting ? "Starting new scratch run…" : "Run again"}
              </Button>
            </div>
          </form>
        </Card>

        <div className="flex min-w-0 flex-col gap-4">
          <Card className="min-w-0 gap-2.5">
            <div className="flex items-center justify-between gap-2">
              <h2 className="text-label font-bold text-foreground">Build &amp; check log</h2>
              <span className="font-mono text-caption text-muted-foreground">{run.refName}</span>
            </div>
            <BuildLog
              graph={null}
              log={run.log ?? (activeRun ? "Waiting for sandbox runner…" : "No log output captured.")}
              running={activeRun}
              downloadName={`scratch-${run.id}.log`}
              projectPath={path}
              commit={run.commitId}
            />
          </Card>

          {(run.runEffects || run.recordedRequests.length > 0) && (
            <Card className="min-w-0 gap-2.5">
              <div className="flex items-center justify-between gap-2">
                <h2 className="text-label font-bold text-foreground">Dry-run recorded HTTP requests</h2>
                <Badge tone="neutral" size="sm">
                  {run.recordedRequests.length}
                </Badge>
              </div>
              {run.recordedRequests.length === 0 ? (
                <p className="text-caption text-muted-foreground">
                  No outbound requests were captured by the dry-run 200 sink during this run.
                </p>
              ) : (
                <Table>
                  <TableHeader>
                    <TableRow>
                      <TableHead>Method</TableHead>
                      <TableHead>Host &amp; path</TableHead>
                      <TableHead>Bytes</TableHead>
                      <TableHead>Time</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {run.recordedRequests.map((req, index) => (
                      <TableRow key={`${req.timestamp}:${req.host}:${req.path}:${index}`}>
                        <TableCell className="font-mono font-semibold">{req.method}</TableCell>
                        <TableCell className="font-mono break-all">
                          {req.host}
                          {req.path}
                        </TableCell>
                        <TableCell className="tabular-nums">{req.contentLength}</TableCell>
                        <TableCell className="text-muted-foreground">
                          <Time value={req.timestamp} />
                        </TableCell>
                      </TableRow>
                    ))}
                  </TableBody>
                </Table>
              )}
            </Card>
          )}

          {history.length > 1 && (
            <Card className="min-w-0 gap-2">
              <h2 className="text-label font-bold text-foreground">Scratch revision chain</h2>
              <ul className="divide-y divide-border">
                {history.map((item) => (
                  <li key={item.id} className="flex items-center gap-2 py-1.5 text-caption">
                    <a
                      href={scratchHref(path, item.id)}
                      className={
                        item.id === run.id
                          ? "font-mono font-bold text-foreground"
                          : "font-mono text-accent hover:text-accent-hover hover:underline"
                      }
                    >
                      #{item.id} ({shortId(item.commitId)})
                    </a>
                    <Badge tone={statusTone(item.status)} size="sm">
                      {item.status}
                    </Badge>
                    <span className="ms-auto text-muted-foreground">
                      <Time value={item.createdAt} />
                    </span>
                  </li>
                ))}
              </ul>
            </Card>
          )}
        </div>
      </div>
    </div>
  );
}
