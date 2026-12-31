"use client";

import * as React from "react";
import {
  type AppDataSummary,
  appData,
  type BackupSummary,
  backUpAppData,
  deleteAppData,
  resizeAppData,
  restoreAppData,
} from "$/app_change";
import type { BackupKind } from "$/enums";
import { useLoad, useTask } from "@/components/requests";
import { SettingsError } from "@/components/settings-nav";
import { EndStuckApp } from "@/components/site-app";
import { FailureReason } from "@/components/site-notes";
import { TextField } from "@/components/text-field";
import { Time } from "@/components/time";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogContent,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTrigger,
} from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { formatSize, shortId } from "@/lib/format";

const KINDS: Record<BackupKind, string> = {
  time: "By time",
  change: "Before another version",
  replaced: "Before it was replaced",
  deleted: "Before it was deleted",
  manual: "By hand",
};

/** A copy that waits is stored soon, and a change ends. */
const askAgain = ({ isChanging, storesSince, backups }: AppDataSummary) =>
  isChanging || storesSince !== null || backups.some((backup) => !backup.isStored && backup.error === null) ? 3000 : null;

/** What an answer of the REST API says went wrong. A proxy in between may answer with something else. */
function messageOf(answer: string): string {
  try {
    const { message } = JSON.parse(answer) as { message?: unknown };
    if (typeof message === "string") return message;
  } catch {
    // Not JSON.
  }
  return "The server gave no files.";
}

/** The stored data of the app of the project at `path`, and its backups. Shows nothing if there never was any. */
export function AppData({ path }: { path: string }) {
  const { data, error, setData, reload } = useLoad(() => appData(path), [path], { pollMs: askAgain });
  const { busy: running, error: failure, run } = useTask();
  const frame = React.useRef<HTMLIFrameElement>(null);
  const [downloading, setDownloading] = React.useState<"asked" | { failed: string } | null>(null);

  if (error !== null && data === undefined) {
    return <SettingsError>The data of the app could not be loaded: {error}</SettingsError>;
  }
  if (!data || (data.sizeMib === null && !data.isUsed && data.backups.length === 0)) return null;
  const busy = running || data.isChanging;
  const change = (work: () => Promise<AppDataSummary>) =>
    void run(async () => {
      setDownloading(null);
      try {
        setData(await work());
      } catch (failure) {
        reload();
        throw failure;
      }
    });

  const download = (backup: string) => {
    if (frame.current === null) return;
    setDownloading("asked");
    frame.current.src = `/api/v1/projects/${path}/sites/backups/${backup}/files`;
  };
  // Files don't load as a page, so this has only what the server says instead of them.
  const refused = () => {
    const text = frame.current?.contentDocument?.body?.textContent;
    if (text) setDownloading({ failed: messageOf(text) });
  };

  return (
    <div className="flex flex-col gap-3 border-t pt-4">
      <iframe ref={frame} title="Download" hidden onLoad={refused} />
      <div className="grid gap-1">
        <h3 className="text-label font-semibold">Data of the app</h3>
        <p className="text-caption">
          <Usage data={data} />
        </p>
        <p className="text-caption text-muted-foreground">
          {data.isElsewhere
            ? "Backups are in the server’s S3 storage. If the server’s disk dies, those since the operator last copied its database are lost."
            : "Backups are on the same machine as the app. If its disk dies, they are gone, too, unless the operator copies them elsewhere."}
        </p>
      </div>
      {failure !== null && <div role="alert" className="text-caption text-destructive"><FailureReason text={failure} /></div>}
      {downloading === "asked" && (
        <p role="status" className="text-caption">The download starts once the files are packed. With much data, that takes some minutes.</p>
      )}
      {downloading !== null && downloading !== "asked" && (
        <div role="alert" className="text-caption text-destructive">Not downloaded: {downloading.failed}</div>
      )}
      {busy && <p role="status" className="text-caption">The data is being changed or backed up. This can take some minutes.</p>}
      {data.storesSince !== null && (
        <div className="flex flex-wrap items-center gap-2">
          <p role="status" className="text-caption text-warning">
            An app that stops has been storing this data since <Time value={data.storesSince} format="dateTime" />. Until it is done, nothing else gets the data.
          </p>
          <EndStuckApp path={path} since={data.storesSince} ended={reload}>End the app</EndStuckApp>
        </div>
      )}
      {data.sizeMib !== null && (
        <div className="flex flex-wrap items-center gap-2">
          <Button type="button" variant="secondary" size="sm" disabled={busy} onClick={() => change(() => backUpAppData(path))}>
            Back up now
          </Button>
          <DeleteData path={path} busy={busy} remove={() => change(() => deleteAppData(path, path))} />
        </div>
      )}
      {data.backups.length > 0 && (
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead className="px-2 py-2 sm:px-3">Backup</TableHead>
              <TableHead className="px-2 py-2 max-sm:hidden sm:px-3">Size</TableHead>
              <TableHead className="px-2 py-2 sm:px-3"><span className="sr-only">Actions</span></TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {data.backups.map((backup) => (
              <Backup key={backup.id} backup={backup} busy={busy} isUsed={data.isUsed} download={() => download(backup.id)}
                restore={(untried) => change(() => restoreAppData(path, backup.id, untried))} />
            ))}
          </TableBody>
        </Table>
      )}
      {data.canResize && data.sizeMib !== null && (
        <Resize key={data.sizeMib} size={data.sizeMib} busy={busy} save={(size) => change(() => resizeAppData(path, size))} />
      )}
    </div>
  );
}

function Usage({ data }: { data: AppDataSummary }) {
  if (data.sizeMib === null) return data.isUsed ? "Nothing yet. The first visitor starts the app." : "Deleted.";
  const size = formatSize(data.sizeMib * 1024 * 1024);
  const { usedBytes, capacityBytes } = data;
  return (
    <>
      {usedBytes !== null && capacityBytes !== null
        ? <span className={usedBytes >= capacityBytes * 0.9 ? "text-warning" : undefined}>{formatSize(usedBytes)} of {formatSize(capacityBytes)}</span>
        : size}
      {!data.isUsed && <> · The version that is online doesn’t use it</>}
      {data.ranAt !== null && <span className="text-muted-foreground"> · <Time value={data.ranAt} prefix="Last start" /></span>}
    </>
  );
}

function Backup({ backup, busy, isUsed, download, restore }: {
  backup: BackupSummary;
  busy: boolean;
  /** Whether a version is online that can be tried on it. */
  isUsed: boolean;
  download: () => void;
  restore: (untried: boolean) => void;
}) {
  const [open, setOpen] = React.useState(false);
  const start = (untried: boolean) => {
    setOpen(false);
    restore(untried);
  };
  return (
    <TableRow>
      <TableCell className="px-2 py-2 align-top whitespace-normal sm:px-3">
        <div className="grid gap-0.5 text-caption">
          <Time value={backup.createdAt} format="dateTime" />
          <span className="text-muted-foreground">
            {KINDS[backup.kind]}
            {backup.commit !== null && <> · <span className="font-mono">{shortId(backup.commit)}</span></>}
            {backup.isStored && <span className="sm:hidden"> · {formatSize(backup.storedBytes)}</span>}
          </span>
          {!backup.isStored && <span className={backup.error === null ? "text-muted-foreground" : "text-destructive"}>{backup.error ?? "Being stored"}</span>}
          {backup.testedAt !== null && backup.testError === null && (
            <span className="text-muted-foreground"><Time value={backup.testedAt} prefix="Tested" />: the app started</span>
          )}
          {backup.testedAt !== null && backup.testError !== null && (
            <div className="text-destructive"><Time value={backup.testedAt} prefix="Tested" />: <FailureReason text={backup.testError} /></div>
          )}
          {backup.expiresAt !== null && <span><Time value={backup.expiresAt} format="dateTime" prefix="Goes on" /></span>}
        </div>
      </TableCell>
      <TableCell className="px-2 py-2 align-top text-caption max-sm:hidden sm:px-3">{backup.isStored && formatSize(backup.storedBytes)}</TableCell>
      <TableCell className="px-2 py-2 align-top sm:px-3">
        <div className="flex flex-wrap justify-end gap-1.5">
          <AlertDialog open={open} onOpenChange={setOpen}>
            <AlertDialogTrigger render={<Button type="button" size="sm" variant="secondary" disabled={busy} />}>Restore</AlertDialogTrigger>
            <AlertDialogContent>
              <AlertDialogHeader title="Restore the data?">
                The app gets the data of <Time value={backup.createdAt} format="dateTime" />. What it has now becomes a backup. The newest five of these, and the first of each day, stay for 7 days.
                {isUsed
                  ? " First, the version that is online is tried on a copy. If it doesn’t start, nothing changes. That can take some minutes."
                  : " No version that uses it is online, so it can’t be tried."}
              </AlertDialogHeader>
              <AlertDialogFooter>
                {isUsed && <Button type="button" variant="secondary" onClick={() => start(true)}>Restore untried</Button>}
                <AlertDialogAction onClick={() => start(!isUsed)}>Restore</AlertDialogAction>
              </AlertDialogFooter>
            </AlertDialogContent>
          </AlertDialog>
          <Button type="button" size="sm" variant="secondary" onClick={download}>Download</Button>
        </div>
      </TableCell>
    </TableRow>
  );
}

function DeleteData({ path, busy, remove }: { path: string; busy: boolean; remove: () => void }) {
  const [open, setOpen] = React.useState(false);
  const [typed, setTyped] = React.useState("");
  return (
    <AlertDialog open={open} onOpenChange={(open) => { setOpen(open); setTyped(""); }}>
      <AlertDialogTrigger render={<Button type="button" size="sm" variant="secondary" disabled={busy} />}>Delete data</AlertDialogTrigger>
      <AlertDialogContent>
        <AlertDialogHeader title="Delete the data of the app?">
          The app stops and starts empty with its next visitor. A last backup is made. It and all others are deleted after 7 days. Until then, you can restore one.
        </AlertDialogHeader>
        <label className="flex flex-col gap-1.5 text-caption">
          <span>Type <code className="font-mono">{path}</code> to confirm.</span>
          <Input value={typed} onChange={(event) => setTyped(event.target.value)} autoComplete="off" autoCapitalize="none" spellCheck={false} />
        </label>
        <AlertDialogFooter>
          <AlertDialogAction disabled={typed !== path} onClick={() => { setOpen(false); remove(); }}>Delete data</AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}

function Resize({ size, busy, save }: { size: number; busy: boolean; save: (size: number) => void }) {
  const [typed, setTyped] = React.useState(String(size));
  const wanted = Number(typed);
  return (
    <form className="grid gap-1" onSubmit={(event) => { event.preventDefault(); save(wanted); }}>
      <div className="flex flex-wrap items-end gap-2">
        <TextField id="app-data-size" label="Size in MiB" type="number" min={size} max={65536} step={1} value={typed} onChange={setTyped} required />
        <Button type="submit" variant="secondary" disabled={busy || !Number.isInteger(wanted) || wanted <= size}>Save</Button>
      </div>
      <p className="text-xs text-muted-foreground">It can only get larger. An app that runs starts again.</p>
    </form>
  );
}
