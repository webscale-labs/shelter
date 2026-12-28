"use client";

import * as React from "react";
import { type ProjectReproducibilityView, projectReproducibility, updateReproducibilitySchedule } from "$/ci_repro";
import { projectScratchRuns } from "$/ci_scratch";
import { removeScipPackageOverride, scipProjectStatus, upsertScipPackageOverride } from "$/scip_index";
import { reproTone } from "@/components/ci/flake-repro";
import { ScratchStatus } from "@/components/ci/scratch-workbench";
import { useLoad, useTask } from "@/components/requests";
import { SettingsError, SettingsSection } from "@/components/settings-nav";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { scratchHref } from "@/lib/project-route";

/** The days as the server counts them; `""` is every day. */
const WEEKDAYS = [
  ["", "Every day (daily)"],
  ["0", "Sunday"],
  ["1", "Monday"],
  ["2", "Tuesday"],
  ["3", "Wednesday"],
  ["4", "Thursday"],
  ["5", "Friday"],
  ["6", "Saturday"],
] as const;

/** The schedule of the reproducibility checks, the SCIP index, and the viewer's scratch runs. */
export function ReproducibilitySettingsSection({ path }: { path: string }) {
  const task = useTask();
  const [notice, setNotice] = React.useState<string | null>(null);
  /** Runs one change at a time and says `done` after it. */
  const change = (done: string, work: () => Promise<void>) => {
    setNotice(null);
    void task.run(async () => {
      await work();
      setNotice(done);
    });
  };

  return (
    <SettingsSection id="reproducibility-scip" title="Reproducibility, SCIP & scratch runs">
      {task.error && <SettingsError>{task.error}</SettingsError>}
      {notice && (
        <p className="rounded-md border border-border bg-secondary/50 px-3 py-2 text-caption">
          {notice}
        </p>
      )}
      <Reproducibility path={path} busy={task.busy} change={change} />
      <ScipIndex path={path} busy={task.busy} change={change} />
      <ScratchRuns path={path} />
    </SettingsSection>
  );
}

type PartProps = { path: string; busy: boolean; change: (done: string, work: () => Promise<void>) => void };

function Reproducibility({ path, busy, change }: PartProps) {
  const { data: repro, error, setData: setRepro } = useLoad(() => projectReproducibility(path), [path]);
  const [edits, setEdits] = React.useState<{ enabled?: boolean; outputs?: string; hour?: string; day?: string }>({});
  const form = { ...scheduleFields(repro), ...edits };

  const save = (event: React.FormEvent) => {
    event.preventDefault();
    const hourUtc = Number.parseInt(form.hour, 10);
    change("Reproducibility schedule updated.", async () => {
      setRepro(await updateReproducibilitySchedule(path, {
        enabled: form.enabled,
        outputsSelector: form.outputs.trim() || "packages",
        hourUtc: Number.isFinite(hourUtc) ? hourUtc : 3,
        dayOfWeek: form.day === "" ? null : Number.parseInt(form.day, 10),
      }));
      setEdits({});
    });
  };

  return (
    <form onSubmit={save} className="space-y-3 rounded-md border p-3.5">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 className="text-label font-semibold">Trunk reproducibility checks</h3>
        <label className="flex items-center gap-2 text-xs font-medium">
          <input
            type="checkbox"
            checked={form.enabled}
            onChange={(event) => setEdits({ ...edits, enabled: event.target.checked })}
          />
          Enable scheduled rebuilds
        </label>
      </div>

      <div className="grid gap-3 sm:grid-cols-3">
        <div className="space-y-1">
          <Label htmlFor="repro-selector">Outputs to check</Label>
          <Input
            id="repro-selector"
            value={form.outputs}
            onChange={(event) => setEdits({ ...edits, outputs: event.target.value })}
            placeholder="packages"
          />
        </div>
        <div className="space-y-1">
          <Label htmlFor="repro-hour">Hour (UTC, 0–23)</Label>
          <Input
            id="repro-hour"
            type="number"
            min={0}
            max={23}
            value={form.hour}
            onChange={(event) => setEdits({ ...edits, hour: event.target.value })}
          />
        </div>
        <div className="space-y-1">
          <Label htmlFor="repro-dow">Cadence</Label>
          <select
            id="repro-dow"
            value={form.day}
            onChange={(event) => setEdits({ ...edits, day: event.target.value })}
            className="h-9 w-full rounded-md border bg-background px-2.5 text-sm"
          >
            {WEEKDAYS.map(([value, label]) => <option key={value} value={value}>{label}</option>)}
          </select>
        </div>
      </div>

      <div className="flex flex-wrap items-center justify-between gap-2">
        <p className="text-xs text-muted-foreground">
          {error !== null ? (
            <span className="text-destructive">Could not load the schedule: {error}</span>
          ) : repro === undefined ? (
            "Loading the schedule…"
          ) : repro.nextRunAt ? (
            <>
              Next check: <Time value={repro.nextRunAt} />
            </>
          ) : (
            "Not scheduled."
          )}
        </p>
        <Button type="submit" size="sm" disabled={busy || repro === undefined}>
          Save schedule
        </Button>
      </div>

      {repro && repro.results.length > 0 && (
        <ul className="divide-y rounded border text-xs">
          {repro.results.map((result) => (
            <li key={result.id} className="space-y-1 px-2.5 py-2">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex flex-wrap items-center gap-1.5">
                  <span className="font-semibold">{result.outputName}</span>
                  <Badge size="sm" tone="outline">{result.system}</Badge>
                  <Badge size="sm" tone={reproTone(result.status)}>{result.status}</Badge>
                  <code className="text-muted-foreground">{result.commitId.slice(0, 12)}</code>
                </div>
                <Time value={result.checkedAt} />
              </div>
              {result.diffFiles.length > 0 && (
                <p className="text-muted-foreground">
                  Differing files: {result.diffFiles.map((file) => `${file.path} (${file.kind})`).join(", ")}
                </p>
              )}
            </li>
          ))}
        </ul>
      )}
    </form>
  );
}

/** The stored schedule as the form has it, and what the form starts with before it is loaded. */
function scheduleFields(repro: ProjectReproducibilityView | undefined) {
  if (!repro) return { enabled: false, outputs: "packages", hour: "3", day: "0" };
  return {
    enabled: repro.enabled,
    outputs: repro.outputsSelector,
    hour: String(repro.hourUtc),
    day: repro.dayOfWeek === null ? "" : String(repro.dayOfWeek),
  };
}

function ScipIndex({ path, busy, change }: PartProps) {
  const { data: scip, error, setData: setScip } = useLoad(() => scipProjectStatus(path), [path]);
  const [manager, setManager] = React.useState("cargo");
  const [name, setName] = React.useState("");
  const [target, setTarget] = React.useState("");

  const add = (event: React.FormEvent) => {
    event.preventDefault();
    change("SCIP package override saved.", async () => {
      setScip(await upsertScipPackageOverride(path, manager.trim(), name.trim(), target.trim()));
      setName("");
      setTarget("");
    });
  };

  return (
    <div className="space-y-3 rounded-md border p-3.5">
      <div>
        <h3 className="text-label font-semibold">SCIP code intelligence</h3>
        {scip?.latestCommitId ? (
          <p className="text-caption text-muted-foreground">
            Indexed commit <code>{scip.latestCommitId.slice(0, 12)}</code> ({scip.fileCount}{" "}
            files, {scip.symbolCount} definitions, source: {scip.source ?? "unknown"}).
          </p>
        ) : (
          <p className="text-caption text-muted-foreground">
            {error !== null && <span className="text-destructive">Could not load the index: {error} </span>}
            Expose <code>scip.&lt;system&gt;.&lt;name&gt;</code> derivations that make an <code>index.scip</code>, or put{" "}
            <code>rust-analyzer</code> or <code>scip-typescript</code> in the default dev shell, for go-to-definition
            and cross-project links.
          </p>
        )}
        {scip?.message && (
          <p className="max-h-40 overflow-y-auto text-caption whitespace-pre-wrap text-muted-foreground">{scip.message}</p>
        )}
      </div>

      <form onSubmit={add} className="grid gap-2 sm:grid-cols-4">
        <Input
          value={manager}
          onChange={(event) => setManager(event.target.value)}
          placeholder="cargo / npm"
          aria-label="Package manager"
        />
        <Input
          value={name}
          onChange={(event) => setName(event.target.value)}
          placeholder="Package name"
          aria-label="Package name"
        />
        <Input
          value={target}
          onChange={(event) => setTarget(event.target.value)}
          placeholder="owner/project"
          aria-label="Target Shelter project"
        />
        <Button type="submit" size="sm" variant="secondary" disabled={busy || !name || !target}>
          Add override
        </Button>
      </form>

      {scip && scip.packageMappings.length > 0 && (
        <ul className="max-h-64 divide-y overflow-y-auto rounded border text-xs">
          {scip.packageMappings.map((mapping) => (
            <li key={`${mapping.isOverride}:${mapping.manager}:${mapping.packageName}`} className="flex items-center justify-between px-2.5 py-1.5">
              <span>
                <code>{mapping.manager}</code> / <strong>{mapping.packageName}</strong> →{" "}
                {mapping.targetProjectPath === null ? "a project you can't read" : <code>{mapping.targetProjectPath}</code>}
              </span>
              {mapping.isOverride && (
                <span className="flex items-center gap-1.5">
                  <Badge size="sm" tone="accent">override</Badge>
                  <Button
                    type="button"
                    variant="secondary"
                    size="sm"
                    disabled={busy}
                    aria-label={`Remove the override of ${mapping.packageName}`}
                    onClick={() => change("SCIP package override removed.", async () => {
                      setScip(await removeScipPackageOverride(path, mapping.manager, mapping.packageName));
                    })}
                  >
                    Remove
                  </Button>
                </span>
              )}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

function ScratchRuns({ path }: { path: string }) {
  const { data: runs, error } = useLoad(() => projectScratchRuns(path, 15), [path]);
  return (
    <div className="space-y-2 rounded-md border p-3.5">
      <div>
        <h3 className="text-label font-semibold">Your scratch CI runs</h3>
        <p className="text-caption text-muted-foreground">
          Run <code>shl ci run [-r REV] [--effects]</code> from your working copy to test without
          creating commits on a bookmark.
        </p>
      </div>

      {error !== null ? (
        <p className="text-caption text-destructive">Could not load your runs: {error}</p>
      ) : runs === undefined ? (
        <p className="text-caption text-muted-foreground">Loading…</p>
      ) : runs.length === 0 ? (
        <p className="text-caption text-muted-foreground">No active scratch runs.</p>
      ) : (
        <ul className="divide-y rounded border text-xs">
          {runs.map((run) => (
            <li key={run.id} className="flex flex-wrap items-center gap-1.5 px-2.5 py-2">
              <a href={scratchHref(path, run.id)} className="font-semibold text-accent hover:underline">
                Scratch #{run.id}
              </a>
              <ScratchStatus status={run.status} />
              {run.runEffects && <Badge size="sm" tone="warning">dry-run effects</Badge>}
              <code className="text-muted-foreground">{run.commitId.slice(0, 12)}</code>
              <span className="ms-auto text-muted-foreground">
                <Time value={run.createdAt} />
              </span>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}
