"use client";

import * as React from "react";
import { fixWrongHashes, wrongHashes } from "$/proposals/wrong_hash";
import { useLoad, useTask } from "@/components/requests";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { shortId } from "@/lib/format";
import { changeHref } from "@/lib/project-route";
import { isFailed } from "@/lib/sandbox-status";

type Job = { jobId: number | null; status: string };

/**
 * The sources of a commit whose hash is wrong, by the CI `jobs` for it, each with the line that has it, and a
 * button that writes the right ones there. Nothing if there are none.
 */
export function WrongHashes({ projectPath, jobs }: { projectPath: string; jobs: Job[] }) {
  const failed = jobs.find((job) => job.jobId !== null && isFailed(job.status));
  if (!failed?.jobId) return null;
  const finished = jobs.map((job) => `${job.jobId} ${job.status}`).join();
  return (
    <CommitHashes
      key={`${projectPath}#${failed.jobId}`}
      projectPath={projectPath}
      jobId={failed.jobId}
      finished={finished}
    />
  );
}

function CommitHashes({ projectPath, jobId, finished }: { projectPath: string; jobId: number; finished: string }) {
  const { data, error } = useLoad(() => wrongHashes(projectPath, jobId), [projectPath, jobId], { refreshOn: [finished] });
  const task = useTask();
  const [saved, setSaved] = React.useState<string | null>(null);
  if (error) return <p role="alert" className="text-caption text-destructive">Could not look for wrong hashes: {error}</p>;
  if (!data?.fixes.length) return null;
  const changes = data.fixes.flatMap(({ change }) => change ?? []);
  return (
    <Alert tone="warning" className="min-w-0">
      <AlertTitle>{data.fixes.length === 1 ? "Wrong hash" : "Wrong hashes"}</AlertTitle>
      <AlertDescription className="flex min-w-0 flex-col items-start gap-3">
        {data.fixes.map(({ hash, change, note }) => (
          <div key={`${hash.wanted} ${hash.found}`} className="flex w-full min-w-0 flex-col gap-1">
            <p className="wrap-anywhere">{hash.url}</p>
            <div className="rounded-md border bg-card px-2.5 py-2 font-mono text-caption wrap-anywhere text-foreground">
              {change && <p className="text-muted-foreground">{change.file}:{change.line}</p>}
              <p>- {change?.old ?? hash.wanted}</p>
              <p>+ {change?.new ?? hash.found}</p>
            </div>
            {note !== null && <p>{note}</p>}
          </div>
        ))}
        {data.note !== null && saved === null && <p>{data.note}</p>}
        {saved !== null ? (
          <p role="status">
            Saved as <a className="font-mono underline" href={changeHref(projectPath, saved)}>{shortId(saved)}</a>.
          </p>
        ) : changes.length > 0 && data.target !== null && (
          <Button
            size="sm"
            disabled={task.busy}
            onClick={() => void task.run(async () => setSaved((await fixWrongHashes(projectPath, jobId, changes)).commitId))}
          >
            {task.busy ? "Saving…" : `Commit ${changes.length === 1 ? "this change" : `${changes.length} changes`} to ${data.target}`}
          </Button>
        )}
        {task.error && <p role="alert" className="text-destructive">{task.error}</p>}
      </AlertDescription>
    </Alert>
  );
}
