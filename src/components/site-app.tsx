"use client";

import * as React from "react";
import { appLog, type SiteApp } from "$/sites";
import { useLoad } from "@/components/requests";
import { FailureReason } from "@/components/site-notes";
import { Time } from "@/components/time";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogHeader, DialogTitle, DialogTrigger } from "@/components/ui/dialog";

const STATES = {
  running: { label: "Running", tone: "success" },
  starting: { label: "Starting", tone: "warning" },
  asleep: { label: "Asleep", tone: "neutral" },
  failed: { label: "Doesn’t start", tone: "danger" },
} as const;

/** What the app of a site does, and since when. */
export function AppState({ app }: { app: SiteApp }) {
  const { label, tone } = STATES[app.state];
  return (
    <span className="flex items-center gap-2 text-caption text-muted-foreground">
      <Badge tone={tone} size="sm">
        {app.state === "starting" && <BadgeDot pulse />}
        {label}
      </Badge>
      {app.since !== null && <Time value={app.since} />}
    </span>
  );
}

/** Opens the log of the app that is online in production of the project at `path`, or in the preview of `proposal`. */
export function AppLogButton({ path, proposal = null }: { path: string; proposal?: number | null }) {
  return (
    <Dialog>
      <DialogTrigger render={<Button type="button" size="sm" variant="secondary" />}>Log</DialogTrigger>
      <DialogContent className="sm:max-w-3xl">
        <DialogHeader>
          <DialogTitle>Log</DialogTitle>
        </DialogHeader>
        <AppLog path={path} proposal={proposal} />
      </DialogContent>
    </Dialog>
  );
}

/** The newest output, which it follows while it is scrolled to the end. */
function AppLog({ path, proposal }: { path: string; proposal: number | null }) {
  const { data: log, error } = useLoad(() => appLog(path, proposal), [path, proposal], { pollMs: () => 2000 });
  const box = React.useRef<HTMLPreElement>(null);
  const atEnd = React.useRef(true);
  React.useLayoutEffect(() => {
    if (box.current && atEnd.current) box.current.scrollTop = box.current.scrollHeight;
  }, [log]);

  if (error !== null) return <p role="alert" className="text-caption text-destructive">{error}</p>;
  if (log === undefined) return <p className="text-caption text-muted-foreground">Loading…</p>;
  if (log === "") return <p className="text-caption text-muted-foreground">Nobody has opened the app since the server started.</p>;
  return (
    <pre
      ref={box}
      tabIndex={0}
      aria-label="Output of the app"
      onScroll={({ currentTarget: { scrollTop, scrollHeight, clientHeight } }) => {
        atEnd.current = scrollHeight - scrollTop - clientHeight < 8;
      }}
      className="focus-ring max-h-[60dvh] min-w-0 overflow-auto rounded-md border bg-card-muted px-3 py-2 font-mono text-[13px]/[20px] whitespace-pre-wrap wrap-anywhere"
    >
      {log}
    </pre>
  );
}

/** Why an app doesn't start, for those who may read its log. */
export function AppFailure({ app }: { app: SiteApp }) {
  return app.reason === null ? null : <div className="text-caption"><FailureReason text={app.reason} /></div>;
}
