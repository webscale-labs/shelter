"use client";

import * as React from "react";
import { refresh } from "@treatjs/client";
import { FormErrors, useField, useForm } from "@treatjs/react";
import { useEventStream } from "@treatjs/stream";
import { href } from "$routes";
import { type CheckRun, CheckStreamEvent, type PrivateInputs, type ProposalSystemRun, proposalCheckGraph, runProposalCheck } from "$/ci";
import type { BuildGraph } from "$/ci_graph";
import { BuildLog } from "@/components/ci/build-log";
import { JobDebugControls } from "@/components/ci/job-debug-controls";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { reduceCheckStream } from "@/lib/build-graph";
import { formatSeconds } from "@/lib/format";
import { withSearch } from "@/lib/project-route";
import { SANDBOX_STATUS } from "@/lib/sandbox-status";
import { CheckResults } from "./check-results";

const caption = "text-caption text-muted-foreground";

/** The sandbox check of one merge group tip: its status, test results, log, and the controls to run it. */
export function CiRunControls({ path, number, commit, group, scope, wiki, enabled, notice, canRun, eligible, run: recordedRun, systemRuns = [], privateInputs }: {
  path: string;
  number: number;
  commit: string;
  group: string;
  /** The label of the group the commit is the tip of, such as `Group 2`. */
  scope: React.ReactNode;
  /** The project is a wiki, which has no checks. */
  wiki: boolean;
  enabled: boolean;
  /** What keeps checks from running, if a runner is missing. */
  notice: string | null;
  canRun: boolean;
  /** The commit is the tip of an unmerged group whose stack is readable. */
  eligible: boolean;
  run: CheckRun | null;
  systemRuns?: ProposalSystemRun[];
  /** Null for who can't run checks. */
  privateInputs: PrivateInputs | null;
}) {
  const withheld = privateInputs?.withheld ?? [];
  const follow = recordedRun?.status === "running" || recordedRun?.status === "queued";
  const [attempt, setAttempt] = React.useState(0);
  // The fragment is not sent: it only makes the URL of the next stream another one.
  const stream = useEventStream(
    follow ? `${withSearch(href("/api/ci/events"), new URLSearchParams({ path, number: String(number), commit }))}#${attempt}` : null,
    { schema: CheckStreamEvent },
  );
  const reduced = React.useMemo(
    () => reduceCheckStream(stream.events, recordedRun),
    [stream.events, recordedRun],
  );
  const run = reduced.run;
  const [fetchedGraph, setFetchedGraph] = React.useState<{ id: string; graph: BuildGraph } | null>(null);
  const graphId = run?.graph?.id ?? null;
  React.useEffect(() => {
    if (reduced.graph !== null || graphId === null) return;
    let active = true;
    proposalCheckGraph(path, number, commit, graphId).then(
      (graph) => { if (active) setFetchedGraph({ id: graphId, graph }); },
      () => {},
    );
    return () => { active = false; };
  }, [path, number, commit, graphId, reduced.graph]);
  const graph = reduced.graph ?? (fetchedGraph?.id === graphId ? fetchedGraph.graph : null);
  const running = run?.status === "running";
  const pending = running || run?.status === "queued";
  const disconnected = stream.error !== undefined || (stream.done && pending);
  const ended = stream.done && !pending;
  const over = stream.done || stream.error !== undefined;
  // The page still says that the run it was rendered with is pending, so its next render must tell
  // whether another one has started.
  React.useEffect(() => {
    if (ended) refresh().catch(() => {});
  }, [ended]);
  // A page rendered after its stream was over shows a run that the stream doesn't.
  React.useEffect(() => {
    if (follow && over) setAttempt((count) => count + 1);
  }, [recordedRun]);
  const form = useForm(runProposalCheck, {
    key: `${group}#${commit}#${withheld.length}`,
    initial: { path, number, commit, group, privateInputs: withheld.join("\n") },
  });
  const pathField = useField(form.fields.path);
  const numberField = useField(form.fields.number);
  const commitField = useField(form.fields.commit);
  const groupField = useField(form.fields.group);
  const privateInputsField = useField(form.fields.privateInputs);
  const duration = run && run.elapsedMs !== null ? formatSeconds(run.elapsedMs) : null;

  return (
    <Card className="min-w-0 p-4">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="font-semibold">Sandbox check</h2>
        {run && <Badge size="sm" tone={SANDBOX_STATUS[run.status].tone}>{running && <BadgeDot pulse />}{SANDBOX_STATUS[run.status].label}</Badge>}
        {run && (run.runnerName || run.targetSystem) && (
          <Badge size="sm" tone="neutral">
            <span className="font-mono">
              {[run.runnerName, run.targetSystem].filter(Boolean).join(" · ")}
            </span>
          </Badge>
        )}
        {scope && <span className={caption}>{scope}</span>}
        {run && duration && !running && <span className={caption}>· {duration}</span>}
        <div className="ms-auto flex flex-wrap items-center gap-1.5">
          {run && (
            <JobDebugControls projectPath={path} jobId={run.jobId} status={run.status} />
          )}
          {enabled && <Button type="button" size="sm" variant="ghost" onClick={() => { refresh().catch(() => window.location.reload()); }}>Refresh</Button>}
        </div>
      </div>
      {systemRuns.length > 1 && (
        <div className="flex flex-wrap items-center gap-1.5 pt-1">
          {systemRuns.map((sr) => (
            <Badge key={sr.system} size="sm" tone={sr.noRunner ? "outline" : SANDBOX_STATUS[sr.status].tone}>
              {sr.status === "running" && <BadgeDot pulse />}
              <span className="font-mono">{sr.system}</span>
              {(sr.noRunner || sr.runnerName) && (
                <span className="opacity-80">· {sr.noRunner ? "no runner" : sr.runnerName}</span>
              )}
            </Badge>
          ))}
        </div>
      )}
      {notice !== null ? (
        <p role="status" className={caption}>{notice}</p>
      ) : !enabled && (
        <p className={caption}>{wiki ? "A wiki has no sandbox checks. Its proposals merge without them." : "Sandbox CI is not enabled on this server."}</p>
      )}
      {run?.report && <>
        <CheckResults key={run.report.id} path={path} number={number} commit={commit} head={run.report} />
        <h3 className="font-semibold">Log</h3>
      </>}
      {!run ? (
        enabled && <p className={caption}>No sandbox check has run for this commit.</p>
      ) : run.log || graph ? (
        <BuildLog
          graph={graph}
          log={run.log}
          running={running}
          downloadName={`proposal-${number}-${commit.slice(0, 8)}.log`}
          projectPath={path}
          commit={commit}
        />
      ) : (
        <p className={caption}>{running ? "The check is running." : pending ? "Waiting for the sandbox runner." : "The run produced no log output."}</p>
      )}
      {enabled && eligible && canRun && !pending && (
        <form {...form.props} className="flex flex-wrap items-center gap-2">
          {form.hidden}
          <input {...pathField.input({ type: "hidden" })} />
          <input {...numberField.input({ type: "hidden" })} />
          <input {...commitField.input({ type: "hidden" })} />
          <input {...groupField.input({ type: "hidden" })} />
          <input {...privateInputsField.input({ type: "hidden" })} />
          {withheld.length > 0 && (
            <Alert tone="warning">
              <AlertTitle>This commit asks for private inputs</AlertTitle>
              <AlertDescription>
                <p>
                  The lock files of the default bookmark don&apos;t have these inputs, so automatic checks of this commit
                  fetch them without the project&apos;s credentials, and fail if they are private:
                </p>
                <ul className="list-disc ps-4 font-mono text-caption break-all">
                  {withheld.map((input) => <li key={input}>{input}</li>)}
                </ul>
                <p>
                  Running the check fetches them with the credentials, and lets the code of this commit read them. Look at
                  the inputs and the changes first. It counts for this commit only, not for later pushes.
                </p>
              </AlertDescription>
            </Alert>
          )}
          <Button type="submit" size="sm" status={form.pending ? "loading" : undefined} disabled={form.pending}>
            {withheld.length > 0 ? "Allow private inputs and run check" : run && run.status !== "passed" ? "Retry check" : "Run check"}
          </Button>
          <FormErrors form={form} />
        </form>
      )}
      {privateInputs?.approvedBy && <p className={caption}>{privateInputs.approvedBy} allowed this commit to use private inputs.</p>}
      {enabled && !eligible && <p className={caption}>Checks run only on the current tip of an unmerged merge group with a readable stack.</p>}
      {enabled && eligible && !canRun && <p className={caption}>Only project maintainers can manually run sandbox checks.</p>}
      {disconnected && pending && <p role="status" className={caption}>Live output disconnected. Refresh to reconnect.</p>}
    </Card>
  );
}
