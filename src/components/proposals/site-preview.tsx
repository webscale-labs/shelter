"use client";

import * as React from "react";
import type { PreviewData, SitePreview } from "$/proposals/dto";
import { allowPreviewData, publishSite, showPreview, withdrawPreviewData } from "$/site_previews";
import { ClosingInputs, FailureReason } from "@/components/site-notes";
import { AlertDialog, AlertDialogAction, AlertDialogContent, AlertDialogFooter, AlertDialogHeader } from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { shortId } from "@/lib/format";

import { useAction } from "./use-action";

/** The link to the hosted preview of a proposal, whose head is the commit `head`. */
export function PreviewLink({ preview, head }: { preview: SitePreview; head: string | null }) {
  const { online } = preview;
  if (!online) return null;
  return (
    <Button variant="secondary" size="sm" render={<a href={online.url} target="_blank" rel="noreferrer" />}>
      {online.commit_id === head ? "Preview" : <span>Preview of <code className="font-mono">{shortId(online.commit_id)}</code></span>}
    </Button>
  );
}

/** What keeps the commit `head` of proposal `#number` from having a preview, and for maintainers the way to allow it. */
export function PreviewNotice({ path, number, preview, head }: {
  path: string;
  number: number;
  preview: SitePreview;
  head: string | null;
}) {
  const { pending, error, run } = useAction();
  const { next } = preview;
  // The page may know of a push that the server has not checked yet.
  if (!next || next.commit_id !== head) return null;
  if (!next.waiting) {
    return (
      <div className="text-caption">
        <p className="font-semibold text-destructive">Preview failed</p>
        {next.reason !== null && <FailureReason text={next.reason} />}
      </div>
    );
  }
  const allowed = preview.can_maintain && (next.needs_approval || !next.hidden_inputs);
  const closed = !next.needs_approval || next.private_inputs.length > 0 || next.hidden_inputs;
  const allow = next.needs_approval
    ? () => showPreview(path, number, next.commit_id)
    : () => publishSite(path, next.deployment, next.private_inputs);
  return (
    <div className="flex flex-wrap items-center gap-2 text-caption">
      {next.needs_approval && <p>Preview waits for a maintainer</p>}
      {closed && <ClosingInputs named={next.private_inputs} hidden={next.hidden_inputs} />}
      {allowed && (
        <Button type="button" size="sm" variant="secondary" disabled={pending} onClick={() => void run(allow)}>
          {next.needs_approval ? "Show preview" : "Publish anyway"}
        </Button>
      )}
      {error && <p role="alert" className="text-destructive">{error}</p>}
      {next.data && <DataControls key={next.commit_id} path={path} number={number} commit={next.commit_id} data={next.data} subject="It" />}
    </div>
  );
}

/** What the preview that is online, of `commit`, can use of the secrets and hosts of previews. */
export function OnlineData({ commit, ...props }: Omit<DataProps, "subject">) {
  return (
    <div className="flex flex-wrap items-center gap-2 text-caption">
      <DataControls key={commit} commit={commit} {...props} subject={<>Preview of <code className="font-mono">{shortId(commit)}</code></>} />
    </div>
  );
}

type DataProps = {
  path: string;
  number: number;
  commit: string;
  data: PreviewData;
  /** What the sentence calls the preview. */
  subject: React.ReactNode;
};

/** What the preview of `commit` can use of the secrets and hosts of previews, and the ways to allow that and to take it back. */
function DataControls({ path, number, commit, data, subject }: DataProps) {
  const { pending, error, run } = useAction();
  const [open, setOpen] = React.useState(false);
  // The dialog keeps what it opened with, also if the page learns of something else meanwhile. The server refuses
  // that if it is out of date.
  const [shown, setShown] = React.useState({ commit, ...data });
  const { allowed, allowed_hosts: hosts } = data;
  const has = allowed.length + hosts.length;
  const allowable = !data.untrusted_build && !data.hidden_inputs && has < data.names.length + data.hosts.length;
  const why = data.untrusted_build
    ? ", as a runner built it that may not have it"
    : data.hidden_inputs ? ", as it contains private inputs that you can’t read" : "";
  return (
    <>
      <p className="min-w-0 wrap-anywhere">
        {subject}{" "}
        {has === 0 || data.untrusted_build ? `gets no preview data${why}` : (
          <>
            {allowed.length > 0 && <>can use <Names names={allowed} /></>}
            {allowed.length > 0 && hosts.length > 0 && " and "}
            {hosts.length > 0 && <>may reach <Names names={hosts} /></>}
          </>
        )}
      </p>
      {allowable && (
        <Button type="button" size="sm" variant="secondary" disabled={pending} onClick={() => { setShown({ commit, ...data }); setOpen(true); }}>
          Allow preview data
        </Button>
      )}
      {has > 0 && (
        <Button type="button" size="sm" variant="secondary" disabled={pending}
          onClick={() => void run(() => withdrawPreviewData(path, number, commit))}>
          Take back
        </Button>
      )}
      {error && <p role="alert" className="text-destructive">{error}</p>}
      <AlertDialog open={open} onOpenChange={setOpen}>
        <AlertDialogContent>
          <AlertDialogHeader title="Allow preview data?">
            The app of commit <code className="font-mono">{shortId(shown.commit)}</code> can then use{" "}
            {shown.names.length === 0 ? "these hosts" : shown.hosts.length === 0 ? "these secrets" : "these secrets and hosts"} of
            previews in any way, and show what it gets to whoever opens it. This counts for no other commit.
          </AlertDialogHeader>
          <ul className="grid gap-1 rounded-md border px-3 py-2 text-caption">
            {shown.names.map((name) => <li key={name} className="font-mono wrap-anywhere">{name}</li>)}
            {shown.hosts.map(({ host, allow_private }) => (
              <li key={host} className="wrap-anywhere">
                <span className="font-mono">{host}</span>{allow_private && " with private addresses"}
              </li>
            ))}
          </ul>
          {shown.hosts.length > 0 && !shown.network && (
            <p className="text-caption">This server gives apps no network, so it can’t reach the hosts.</p>
          )}
          <Outsiders names={shown.outsiders} unknown={shown.unknown_changes} />
          {shown.private_inputs.length > 0 && (
            <div className="text-caption"><ClosingInputs named={shown.private_inputs} hidden={false} /></div>
          )}
          <AlertDialogFooter pending={pending}>
            <AlertDialogAction variant="primary" disabled={pending}
              onClick={() => void run(() => allowPreviewData(path, number, shown.commit, { names: shown.names, hosts: shown.hosts, private_inputs: shown.private_inputs }).finally(() => setOpen(false)))}>
              Allow
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </>
  );
}

function Names({ names }: { names: readonly string[] }) {
  return names.map((name, index) => (
    <span key={name}>{index > 0 && ", "}<code className="font-mono">{name}</code></span>
  ));
}

/** Who changed the proposal without a role in the project, if someone did. */
function Outsiders({ names, unknown }: { names: readonly string[]; unknown: boolean }) {
  if (names.length === 0 && !unknown) return null;
  return (
    <div className="grid gap-1 text-caption">
      {names.length > 0 && (
        <p className="wrap-anywhere">
          Pushed to this proposal without a role in the project: <strong>{names.join(", ")}</strong>
        </p>
      )}
      {unknown && <p>Some of its changes are from Shelter itself or from someone unknown.</p>}
    </div>
  );
}
