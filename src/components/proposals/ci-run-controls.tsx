"use client";

import type * as React from "react";
import { refresh } from "@treatjs/client";
import { FormErrors, useField, useForm } from "@treatjs/react";
import { useEventStream } from "@treatjs/stream";
import { href } from "$routes";
import { CheckRun, runProposalCheck } from "$/ci";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { withSearch } from "@/lib/project-route";

const statusLabels = {
  queued: "Queued",
  running: "Running",
  passed: "Passed",
  failed: "Failed",
  timed_out: "Timed out",
  error: "Error",
} as const;
const statusTones = { queued: "neutral", running: "warning", passed: "success", failed: "danger", timed_out: "danger", error: "danger" } as const;
const caption = "text-caption text-muted-foreground";

function elapsed(value: number | null) {
  if (value === null) return null;
  return `${(value / 1_000).toFixed(value < 10_000 ? 1 : 0)}s`;
}

/** The sandbox check of one merge group tip: its status, log, and the controls to run it. */
export function CiRunControls({ path, number, commit, group, scope, enabled, canRun, eligible, run: recordedRun }: {
  path: string;
  number: number;
  commit: string;
  group: string;
  /** The label of the group the commit is the tip of, such as `Group 2`. */
  scope: React.ReactNode;
  enabled: boolean;
  canRun: boolean;
  /** The commit is the tip of an unmerged group whose stack is readable. */
  eligible: boolean;
  run: CheckRun | null;
}) {
  const follow = recordedRun?.status === "running" || recordedRun?.status === "queued";
  const stream = useEventStream(
    follow ? withSearch(href("/api/ci/events"), new URLSearchParams({ path, number: String(number), commit })) : null,
    { schema: CheckRun },
  );
  const live = stream.events.at(-1)?.value ?? null;
  const run = live ?? recordedRun;
  const running = run?.status === "running";
  const pending = running || run?.status === "queued";
  const disconnected = stream.error !== undefined || (stream.done && pending);
  const form = useForm(runProposalCheck, {
    key: `${group}#${commit}`,
    initial: { path, number, commit, group },
  });
  const pathField = useField(form.fields.path);
  const numberField = useField(form.fields.number);
  const commitField = useField(form.fields.commit);
  const groupField = useField(form.fields.group);
  const duration = elapsed(run?.elapsedMs ?? null);

  return (
    <Card className="min-w-0 p-4">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="font-semibold">Sandbox check</h2>
        {run && <Badge size="sm" tone={statusTones[run.status]}>{running && <BadgeDot pulse />}{statusLabels[run.status]}</Badge>}
        {scope && <span className={caption}>{scope}</span>}
        {run && duration && !running && <span className={caption}>· {duration}</span>}
        {enabled && <Button type="button" size="sm" variant="ghost" className="ms-auto" onClick={() => { refresh().catch(() => window.location.reload()); }}>Refresh</Button>}
      </div>
      {!enabled && <p className={caption}>Sandbox CI is not enabled on this server.</p>}
      {!run ? (
        enabled && <p className={caption}>No sandbox check has run for this commit.</p>
      ) : run.log ? (
        <pre className="max-h-96 overflow-auto rounded-md border bg-card-muted px-3 py-2 font-mono text-[13px]/[20px] whitespace-pre-wrap break-words">{run.log}</pre>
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
          <Button type="submit" size="sm" status={form.pending ? "loading" : undefined} disabled={form.pending}>
            {run && run.status !== "passed" ? "Retry check" : "Run check"}
          </Button>
          <FormErrors form={form} />
        </form>
      )}
      {enabled && !eligible && <p className={caption}>Checks run only on the current tip of an unmerged merge group with a readable stack.</p>}
      {enabled && eligible && !canRun && <p className={caption}>Only project maintainers can manually run sandbox checks.</p>}
      {disconnected && pending && <p role="status" className={caption}>Live output disconnected. Refresh to reconnect.</p>}
      <p className={caption}>Advisory unless the project requires checks to merge; a passing run of this exact candidate then satisfies the gate.</p>
    </Card>
  );
}
