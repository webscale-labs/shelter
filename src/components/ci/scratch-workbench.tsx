"use client";

import * as React from "react";
import { navigate, TreatServerError } from "@treatjs/client";
import { useEventStream } from "@treatjs/stream";
import { href } from "$routes";
import { type CheckRun, CheckStreamEvent } from "$/ci";
import {
  type ScratchRunView,
  type ScratchRunWorkbench,
  deleteScratchRun,
  promoteScratchToProposal,
  readScratchFile,
  rerunScratch,
  scratchRunWorkbench,
} from "$/ci_scratch";
import { BuildLog } from "@/components/ci/build-log";
import { JobDebugControls } from "@/components/ci/job-debug-controls";
import { LeaveGuard } from "@/components/leave-guard";
import { errorMessage } from "@/components/problem";
import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogTrigger,
} from "@/components/ui/alert-dialog";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { reduceCheckStream } from "@/lib/build-graph";
import { copyWithToast } from "@/lib/clipboard";
import { plural, shortId } from "@/lib/format";
import { projectHref, proposalHref, scratchHref, withSearch } from "@/lib/project-route";
import { SANDBOX_STATUS } from "@/lib/sandbox-status";

/** How long after a lost event stream or a failed read the page asks again. */
const RETRY_MS = 3_000;

const pending = (status: string) => status === "queued" || status === "running";

/** The badge of the status of a scratch run. */
export function ScratchStatus({ status }: { status: string }) {
  const { label, tone } =
    status in SANDBOX_STATUS
      ? SANDBOX_STATUS[status as keyof typeof SANDBOX_STATUS]
      : { label: status === "superseded" ? "Replaced" : status, tone: "outline" as const };
  return (
    <Badge tone={tone} size="sm">
      {status === "running" && <BadgeDot pulse />}
      {label}
    </Badge>
  );
}

/** The run as its event stream starts from it. A replaced run has no such status, and no stream. */
function asCheckRun(run: ScratchRunView): CheckRun {
  return {
    status: run.status in SANDBOX_STATUS && run.status !== "disabled" ? (run.status as CheckRun["status"]) : "error",
    log: run.log ?? "",
    elapsedMs: null,
    report: null,
    graph: null,
    targetSystem: run.targetSystem,
    runnerName: null,
    jobId: run.jobId,
  };
}

/**
 * The page of a scratch run (`/[owner]/[project]/scratch/[id]`): its live output and build steps,
 * the files of its hidden commit to edit and run again, the requests a dry run recorded, and the
 * promotion of a passing run to a proposal.
 */
export function ScratchWorkbench({ path, scratchId }: { path: string; scratchId: number }) {
  // Another run is another page: nothing of this one may end up there.
  return <Workbench key={`${path}/${scratchId}`} path={path} scratchId={scratchId} />;
}

function Workbench({ path, scratchId }: { path: string; scratchId: number }) {
  const [workbench, setWorkbench] = React.useState<ScratchRunWorkbench | null>(null);
  const [loadError, setLoadError] = React.useState<string | null>(null);
  /** Counts the reads of the workbench, and the event streams with them. */
  const [attempt, setAttempt] = React.useState(0);

  React.useEffect(() => {
    let active = true;
    let timer: number | undefined;
    scratchRunWorkbench(path, scratchId).then(
      (data) => {
        if (!active) return;
        setWorkbench(data);
        setLoadError(null);
      },
      (error) => {
        if (!active) return;
        setLoadError(errorMessage(error));
        const gone = error instanceof TreatServerError && error.status < 500;
        if (!gone) timer = window.setTimeout(() => setAttempt((count) => count + 1), RETRY_MS);
      },
    );
    return () => {
      active = false;
      window.clearTimeout(timer);
    };
  }, [path, scratchId, attempt]);

  const follow = workbench !== null && pending(workbench.run.status);
  // The fragment is not sent: it only makes the URL of the next stream another one.
  const stream = useEventStream(
    follow
      ? `${withSearch(href("/api/ci/scratch-events"), new URLSearchParams({ path, id: String(scratchId) }))}#${attempt}`
      : null,
    { schema: CheckStreamEvent },
  );
  const over = follow && (stream.done || stream.error !== undefined);
  const recorded = React.useMemo(() => (workbench === null ? null : asCheckRun(workbench.run)), [workbench]);
  const live = React.useMemo(() => reduceCheckStream(stream.events, recorded), [stream.events, recorded]);
  const ended = live.run !== null && !pending(live.run.status);
  // The stream only has the output. The rest of the run, such as its recorded requests, comes with
  // another read, which also tells how a run went on after a lost stream.
  React.useEffect(() => {
    if (!over) return;
    const timer = window.setTimeout(() => setAttempt((count) => count + 1), ended ? 0 : RETRY_MS);
    return () => window.clearTimeout(timer);
  }, [over, ended]);

  if (workbench === null) {
    return loadError === null ? (
      <p className="text-label text-muted-foreground">Loading scratch run #{scratchId}…</p>
    ) : (
      <Alert tone="danger">
        <AlertTitle>Could not load scratch run #{scratchId}</AlertTitle>
        <AlertDescription>{loadError}</AlertDescription>
      </Alert>
    );
  }

  const { isOwner, files, history } = workbench;
  // A replaced run keeps its status: the stream has none for it.
  const run = follow && live.run !== null ? { ...workbench.run, status: live.run.status, log: live.run.log } : workbench.run;
  const graph = live.graph ?? workbench.graph;
  const activeRun = pending(run.status);

  return (
    <div className="flex min-w-0 flex-col gap-4">
      <header className="flex min-w-0 flex-wrap items-start gap-3">
        <div className="flex min-w-0 flex-1 basis-72 flex-col gap-1">
          <div className="flex flex-wrap items-center gap-2">
            <h1 className="font-display text-lead text-foreground">Scratch run #{run.id}</h1>
            <ScratchStatus status={run.status} />
            {run.runEffects && (
              <Badge tone="accent" size="sm">
                {run.effect === null ? "dry-run effects" : `dry run of ${run.effect}`}
              </Badge>
            )}
          </div>
          <p className="flex flex-wrap items-center gap-x-1.5 text-caption text-muted-foreground">
            <span>hidden commit</span>
            <span className="font-mono text-foreground">{shortId(run.commitId)}</span>
            <span>· change</span>
            <span className="font-mono text-foreground">{shortId(run.changeId)}</span>
            {run.targetSystem !== null && <span className="font-mono">· {run.targetSystem}</span>}
            <span>·</span>
            <Time value={run.createdAt} prefix="started" />
            <span>·</span>
            <Time value={run.expiresAt} prefix="expires" />
          </p>
        </div>

        <div className="flex min-w-0 flex-wrap items-center gap-2">
          <JobDebugControls projectPath={path} jobId={run.jobId} status={run.status} />
          <Button
            type="button"
            variant="secondary"
            onClick={() => copyWithToast(run.jjBringBackCommand, "Copied the command")}
          >
            Copy jj restore
          </Button>
          <DeleteRun path={path} run={run} />
          <Button variant="ghost" render={<a href={projectHref(path, "/flake")} />}>
            Back to Flake
          </Button>
        </div>
      </header>

      {loadError !== null && (
        <Alert tone="warning">
          <AlertTitle>Could not refresh this run</AlertTitle>
          <AlertDescription>{loadError}</AlertDescription>
        </Alert>
      )}

      {isOwner && run.status === "passed" && <PromoteRun path={path} run={run} />}

      <div className="grid min-w-0 gap-4 lg:grid-cols-2 lg:items-start">
        <FileEditor path={path} run={workbench.run} files={files} isOwner={isOwner} />

        <div className="flex min-w-0 flex-col gap-4">
          <Card className="min-w-0 gap-2.5">
            <h2 className="text-label font-bold text-foreground">Build &amp; check log</h2>
            {/* Without links to the code: its pages don't show the hidden commit. */}
            <BuildLog
              graph={graph}
              log={run.log ? run.log : activeRun ? "Waiting for sandbox runner…" : "No log output captured."}
              running={activeRun}
              downloadName={`scratch-${run.id}.log`}
            />
          </Card>

          {run.runEffects && !activeRun && <DryRun log={run.log} requests={run.recordedRequests} />}

          {history.length > 1 && (
            <Card className="min-w-0 gap-2">
              <h2 className="text-label font-bold text-foreground">Runs of this change</h2>
              <ul className="divide-y divide-border">
                {history.map((item) => (
                  <li key={item.id} className="flex items-center gap-2 py-1.5 text-caption">
                    <a
                      href={scratchHref(path, item.id)}
                      aria-current={item.id === run.id ? "page" : undefined}
                      className={
                        item.id === run.id
                          ? "font-mono font-bold text-foreground"
                          : "font-mono text-accent hover:text-accent-hover hover:underline"
                      }
                    >
                      #{item.id} ({shortId(item.commitId)})
                    </a>
                    <ScratchStatus status={item.id === run.id ? run.status : item.status} />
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

/** What a dry run printed and what it would have sent. The steps of the build log have neither. */
function DryRun({ log, requests }: { log: string | null; requests: ScratchRunView["recordedRequests"] }) {
  // `shelter_effects::dry_run` starts each effect with this line, after the output of the checks.
  const start = log?.indexOf("\nDry run of the effect ") ?? -1;
  return (
    <Card className="min-w-0 gap-2.5">
      <div className="flex items-center justify-between gap-2">
        <h2 className="text-label font-bold text-foreground">Dry run</h2>
        {requests !== null && (
          <Badge tone="neutral" size="sm">
            {requests.length} {plural(requests.length, "request")}
          </Badge>
        )}
      </div>
      {log !== null && start >= 0 && (
        <pre className="max-h-80 overflow-auto rounded-md border bg-card-muted px-3 py-2 font-mono text-[12px]/[18px] whitespace-pre-wrap break-words text-foreground">
          {log.slice(start + 1)}
        </pre>
      )}
      {requests === null ? (
        <p className="text-caption text-muted-foreground">
          No dry run to show. The effects run only after the checks passed; the log says how the run ended.
        </p>
      ) : requests.length === 0 ? (
        <p className="text-caption text-muted-foreground">The effects made no request that the dry run recorded.</p>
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
            {requests.map((req, index) => (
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
  );
}

function DeleteRun({ path, run }: { path: string; run: ScratchRunView }) {
  const [open, setOpen] = React.useState(false);
  const [deleting, setDeleting] = React.useState(false);
  const [error, setError] = React.useState<string | null>(null);
  const remove = async () => {
    setDeleting(true);
    setError(null);
    try {
      await deleteScratchRun(path, run.id);
      void navigate(projectHref(path, "/flake"));
    } catch (failure) {
      setError(errorMessage(failure));
      setDeleting(false);
    }
  };
  return (
    <AlertDialog open={open} onOpenChange={(next) => { if (!deleting) setOpen(next); }}>
      <AlertDialogTrigger render={<Button type="button" variant="ghost" />}>Delete</AlertDialogTrigger>
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>Delete scratch run #{run.id}?</AlertDialogTitle>
          <AlertDialogDescription>
            This deletes its log and its hidden commit, and stops it if it is running. A proposal made from it stays.
          </AlertDialogDescription>
        </AlertDialogHeader>
        {error !== null && (
          <Alert tone="danger">
            <AlertDescription>{error}</AlertDescription>
          </Alert>
        )}
        <AlertDialogFooter>
          <AlertDialogCancel disabled={deleting}>Keep</AlertDialogCancel>
          <AlertDialogAction disabled={deleting} onClick={() => void remove()}>
            {deleting ? "Deleting…" : "Delete run"}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}

function PromoteRun({ path, run }: { path: string; run: ScratchRunView }) {
  const [open, setOpen] = React.useState(false);
  const [title, setTitle] = React.useState(`Scratch #${run.id} (${shortId(run.changeId)})`);
  const [body, setBody] = React.useState("");
  const [promoting, setPromoting] = React.useState(false);
  const [error, setError] = React.useState<string | null>(null);

  if (!open) {
    return (
      <div>
        <Button type="button" onClick={() => setOpen(true)}>
          Promote to proposal
        </Button>
      </div>
    );
  }
  const promote = async (event: React.FormEvent) => {
    event.preventDefault();
    setPromoting(true);
    setError(null);
    try {
      const number = await promoteScratchToProposal(path, run.id, title.trim(), body.trim());
      void navigate(proposalHref(path, number));
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      setPromoting(false);
    }
  };
  return (
    <Card className="min-w-0 gap-3">
      <div className="flex items-center justify-between gap-2">
        <h2 className="text-label font-bold text-foreground">Promote scratch commit to a Proposal</h2>
        <Button type="button" size="sm" variant="ghost" onClick={() => setOpen(false)}>
          Cancel
        </Button>
      </div>
      <form onSubmit={(event) => void promote(event)} className="flex flex-col gap-2.5">
        <div className="flex flex-col gap-1">
          <Label htmlFor="scratch-proposal-title">Proposal title</Label>
          <Input id="scratch-proposal-title" value={title} onChange={(event) => setTitle(event.target.value)} required />
        </div>
        <div className="flex flex-col gap-1">
          <Label htmlFor="scratch-proposal-body">Description (optional)</Label>
          <Textarea
            id="scratch-proposal-body"
            rows={3}
            value={body}
            onChange={(event) => setBody(event.target.value)}
            placeholder="Summarize what this verified scratch change fixes…"
          />
        </div>
        {error !== null && (
          <Alert tone="danger">
            <AlertDescription>{error}</AlertDescription>
          </Alert>
        )}
        <div className="flex items-center gap-2">
          <Button type="submit" disabled={promoting || !title.trim()}>
            {promoting ? "Creating proposal…" : "Create proposal from scratch commit"}
          </Button>
        </div>
      </form>
    </Card>
  );
}

/** A file in the editor. `saved` is what the commit has, or `null` for a file that it lacks. */
type OpenFile = { saved: string | null; text: string };

const edited = (file: OpenFile) => file.text !== (file.saved ?? "") || file.saved === null;

/**
 * The files of the run's commit. Each keeps its own text, so switching between files loses nothing,
 * and "Run again" sends every edited one.
 */
function FileEditor({ path, run, files, isOwner }: {
  path: string;
  run: ScratchRunView;
  files: string[];
  isOwner: boolean;
}) {
  const [opened, setOpened] = React.useState<ReadonlyMap<string, OpenFile>>(new Map());
  /** The file that the editor shows. */
  const [current, setCurrent] = React.useState<string | null>(null);
  /** The file that is loading, or that failed to. */
  const [loading, setLoading] = React.useState<string | null>(null);
  const [failure, setFailure] = React.useState<{ file: string; message: string; missing: boolean } | null>(null);
  const [typed, setTyped] = React.useState("");
  const [runEffects, setRunEffects] = React.useState(run.runEffects);
  const [submitting, setSubmitting] = React.useState(false);
  const [submitError, setSubmitError] = React.useState<string | null>(null);
  const editor = React.useRef<HTMLTextAreaElement>(null);
  /** The number of the last file asked for: only its answer counts. */
  const request = React.useRef(0);

  const show = (file: string) => {
    request.current += 1;
    setLoading(null);
    setFailure(null);
    setCurrent(file);
    setTyped(file);
  };
  const open = (raw: string) => {
    const file = raw.trim();
    if (!file) return;
    if (opened.has(file)) {
      show(file);
      return;
    }
    const asked = (request.current += 1);
    setLoading(file);
    setFailure(null);
    readScratchFile(path, run.id, file).then(
      (saved) => {
        if (request.current !== asked) return;
        setOpened((files) => new Map(files).set(file, { saved, text: saved }));
        show(file);
      },
      (error) => {
        if (request.current !== asked) return;
        setLoading(null);
        const missing = error instanceof TreatServerError && error.code === "file-not-found";
        setFailure({ file, message: errorMessage(error), missing });
      },
    );
  };
  const first = files[0];
  React.useEffect(() => {
    if (first !== undefined) open(first);
    // Only once: a later list of the same commit is the same.
  }, []);

  const changed = [...opened].filter(([, file]) => edited(file));
  const file = current === null ? undefined : opened.get(current);

  const rerun = async (event: React.FormEvent) => {
    event.preventDefault();
    setSubmitting(true);
    setSubmitError(null);
    try {
      const edits = changed.map(([filePath, { text }]) => ({ filePath, content: text }));
      const next = await rerunScratch(path, run.id, { edits, runEffects });
      // They are in the commit of the next run now, so there is nothing to ask about.
      setOpened(new Map());
      void navigate(scratchHref(path, next.id));
    } catch (error) {
      setSubmitError(errorMessage(error));
      setSubmitting(false);
    }
  };

  return (
    <Card className="min-w-0 gap-3">
      <LeaveGuard when={changed.length > 0} title="Leave without running your edits?" home={() => editor.current}>
        Your changes to {changed.map(([name]) => name).join(", ")} are only on this page.
      </LeaveGuard>
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="text-label font-bold text-foreground">Edit &amp; run again</h2>
        {!isOwner && (
          <Badge tone="outline" size="sm">
            Read-only (owner only)
          </Badge>
        )}
      </div>

      <form
        onSubmit={(event) => {
          event.preventDefault();
          open(typed);
        }}
        className="flex flex-wrap items-center gap-2"
      >
        {(files.length > 0 || opened.size > 0) && (
          <select
            aria-label="Choose a file in this scratch commit"
            value={current ?? ""}
            onChange={(event) => open(event.target.value)}
            className="max-w-full rounded-md border border-border bg-background px-2.5 py-1.5 font-mono text-caption text-foreground"
          >
            <option value="">Custom path…</option>
            {[...new Set([...files, ...opened.keys()])].map((item) => {
              const state = opened.get(item);
              return (
                <option key={item} value={item}>
                  {item}
                  {state === undefined || !edited(state) ? "" : state.saved === null ? " (new)" : " (edited)"}
                </option>
              );
            })}
          </select>
        )}
        <Input
          aria-label="File path"
          value={typed}
          onChange={(event) => setTyped(event.target.value)}
          placeholder="flake.nix"
          className="min-w-40 flex-1 font-mono text-caption"
        />
        <Button type="submit" size="sm" variant="secondary" disabled={loading !== null || !typed.trim()}>
          {loading !== null ? "Loading…" : "Open"}
        </Button>
      </form>

      {failure !== null && (
        <Alert tone={failure.missing ? "warning" : "danger"}>
          <AlertTitle>{failure.file}</AlertTitle>
          <AlertDescription>
            <p>{failure.message}</p>
            {failure.missing && isOwner && (
              <Button
                type="button"
                size="sm"
                variant="secondary"
                className="mt-2"
                onClick={() => {
                  setOpened((files) => new Map(files).set(failure.file, { saved: null, text: "" }));
                  show(failure.file);
                }}
              >
                Create this file
              </Button>
            )}
          </AlertDescription>
        </Alert>
      )}

      <form onSubmit={(event) => void rerun(event)} className="flex min-w-0 flex-col gap-2.5">
        {current !== null && file !== undefined ? (
          <div className="flex min-w-0 flex-col gap-1">
            <Label htmlFor="scratch-file" className="font-mono text-caption wrap-anywhere">
              {current}
              {file.saved === null ? " (new)" : edited(file) ? " (edited)" : ""}
            </Label>
            <Textarea
              id="scratch-file"
              ref={editor}
              value={file.text}
              onChange={(event) => {
                const text = event.target.value;
                setOpened((files) => new Map(files).set(current, { ...file, text }));
              }}
              readOnly={!isOwner || submitting}
              rows={20}
              className="font-mono text-[13px]/[20px]"
              spellCheck={false}
            />
          </div>
        ) : (
          <p className="text-caption text-muted-foreground">
            {loading !== null ? `Loading ${loading}…` : "Open a file to edit it."}
          </p>
        )}

        {submitError !== null && (
          <Alert tone="danger">
            <AlertDescription>{submitError}</AlertDescription>
          </Alert>
        )}

        {isOwner && (
          <div className="flex flex-wrap items-center justify-between gap-2">
            <label className="flex items-center gap-2 text-caption text-foreground">
              <Switch checked={runEffects} onCheckedChange={setRunEffects} disabled={submitting} />
              <span>Include dry-run effects</span>
            </label>
            <div className="flex items-center gap-2">
              {file !== undefined && edited(file) && current !== null && (
                <Button
                  type="button"
                  variant="ghost"
                  disabled={submitting}
                  onClick={() => {
                    const files = new Map(opened);
                    if (file.saved === null) {
                      files.delete(current);
                      setCurrent(null);
                    } else {
                      files.set(current, { ...file, text: file.saved });
                    }
                    setOpened(files);
                  }}
                >
                  Discard edit
                </Button>
              )}
              <Button type="submit" disabled={submitting}>
                {submitting
                  ? "Starting new scratch run…"
                  : changed.length === 0
                    ? "Run again"
                    : `Run with ${changed.length} edited ${changed.length === 1 ? "file" : "files"}`}
              </Button>
            </div>
          </div>
        )}
      </form>
    </Card>
  );
}
