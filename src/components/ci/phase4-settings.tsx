"use client";

import * as React from "react";
import {
  type ProjectReproducibilityView,
  projectReproducibility,
  updateReproducibilitySchedule,
} from "$/ci_repro";
import { type ScratchRunView, projectScratchRuns } from "$/ci_scratch";
import {
  type ScipProjectStatusView,
  removeScipPackageOverride,
  scipProjectStatus,
  upsertScipPackageOverride,
} from "$/scip_index";
import { ScratchStatus } from "@/components/ci/scratch-workbench";
import { errorMessage } from "@/components/problem";
import { SettingsSection } from "@/components/settings-nav";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { scratchHref } from "@/lib/project-route";

const WEEKDAYS: { value: string; label: string }[] = [
  { value: "", label: "Every day (daily)" },
  { value: "0", label: "Sunday" },
  { value: "1", label: "Monday" },
  { value: "2", label: "Tuesday" },
  { value: "3", label: "Wednesday" },
  { value: "4", label: "Thursday" },
  { value: "5", label: "Friday" },
  { value: "6", label: "Saturday" },
];

export function ReproducibilityAndScipSection({ path }: { path: string }) {
  const [repro, setRepro] = React.useState<ProjectReproducibilityView | null>(null);
  const [scip, setScip] = React.useState<ScipProjectStatusView | null>(null);
  const [scratches, setScratches] = React.useState<ScratchRunView[] | null>(null);
  /** Why each of the three reads failed. */
  const [failures, setFailures] = React.useState<{ repro?: string; scip?: string; scratch?: string }>({});
  const [error, setError] = React.useState<string | null>(null);
  const [notice, setNotice] = React.useState<string | null>(null);
  const [busy, setBusy] = React.useState(false);

  // Reproducibility schedule form state
  const [reproEnabled, setReproEnabled] = React.useState(false);
  const [outputsSelector, setOutputsSelector] = React.useState("packages");
  const [hourUtc, setHourUtc] = React.useState("3");
  const [dayOfWeek, setDayOfWeek] = React.useState("0");

  // SCIP package override form state
  const [pkgManager, setPkgManager] = React.useState("cargo");
  const [pkgName, setPkgName] = React.useState("");
  const [targetProject, setTargetProject] = React.useState("");

  const applyRepro = React.useCallback((r: ProjectReproducibilityView) => {
    setRepro(r);
    setReproEnabled(r.enabled);
    setOutputsSelector(r.outputsSelector);
    setHourUtc(String(r.hourUtc));
    setDayOfWeek(r.dayOfWeek == null ? "" : String(r.dayOfWeek));
  }, []);

  React.useEffect(() => {
    let active = true;
    setFailures({});
    setRepro(null);
    setScip(null);
    setScratches(null);
    const settle = <T,>(name: "repro" | "scip" | "scratch", read: Promise<T>, apply: (value: T) => void) => {
      read.then(
        (value) => {
          if (active) apply(value);
        },
        (failure: unknown) => {
          if (active) setFailures((others) => ({ ...others, [name]: errorMessage(failure) }));
        },
      );
    };
    settle("repro", projectReproducibility(path), applyRepro);
    settle("scip", scipProjectStatus(path), setScip);
    settle("scratch", projectScratchRuns(path, 15), setScratches);
    return () => {
      active = false;
    };
  }, [path, applyRepro]);

  const handleSaveRepro = async (event: React.FormEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(null);
    setNotice(null);
    try {
      const hr = Number.parseInt(hourUtc, 10);
      const dow = dayOfWeek === "" ? null : Number.parseInt(dayOfWeek, 10);
      const updated = await updateReproducibilitySchedule(path, {
        enabled: reproEnabled,
        outputsSelector: outputsSelector.trim() || "packages",
        hourUtc: Number.isFinite(hr) ? hr : 3,
        dayOfWeek: dow,
      });
      applyRepro(updated);
      setNotice("Reproducibility schedule updated.");
    } catch (err: unknown) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const handleAddScipOverride = async (event: React.FormEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(null);
    setNotice(null);
    try {
      const updated = await upsertScipPackageOverride(
        path,
        pkgManager.trim(),
        pkgName.trim(),
        targetProject.trim(),
      );
      setScip(updated);
      setPkgName("");
      setTargetProject("");
      setNotice("SCIP package override saved.");
    } catch (err: unknown) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const handleRemoveScipOverride = async (manager: string, packageName: string) => {
    setBusy(true);
    setError(null);
    setNotice(null);
    try {
      setScip(await removeScipPackageOverride(path, manager, packageName));
      setNotice("SCIP package override removed.");
    } catch (err: unknown) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <SettingsSection
      id="reproducibility-scip"
      title="Reproducibility, SCIP & scratch runs"
    >
      {error && (
        <p role="alert" className="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-caption text-destructive">
          {error}
        </p>
      )}
      {notice && (
        <p className="rounded-md border border-border bg-secondary/50 px-3 py-2 text-caption">
          {notice}
        </p>
      )}

      {/* Reproducibility */}
      <form onSubmit={(e) => void handleSaveRepro(e)} className="space-y-3 rounded-md border p-3.5">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h3 className="text-label font-semibold">Trunk reproducibility checks</h3>
          <label className="flex items-center gap-2 text-xs font-medium">
            <input
              type="checkbox"
              checked={reproEnabled}
              onChange={(e) => setReproEnabled(e.target.checked)}
            />
            Enable scheduled rebuilds (off by default)
          </label>
        </div>

        <div className="grid gap-3 sm:grid-cols-3">
          <div className="space-y-1">
            <Label htmlFor="repro-selector">Outputs to check</Label>
            <Input
              id="repro-selector"
              value={outputsSelector}
              onChange={(e) => setOutputsSelector(e.target.value)}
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
              value={hourUtc}
              onChange={(e) => setHourUtc(e.target.value)}
            />
          </div>
          <div className="space-y-1">
            <Label htmlFor="repro-dow">Cadence</Label>
            <select
              id="repro-dow"
              value={dayOfWeek}
              onChange={(e) => setDayOfWeek(e.target.value)}
              className="h-9 w-full rounded-md border bg-background px-2.5 text-sm"
            >
              {WEEKDAYS.map((w) => (
                <option key={w.value} value={w.value}>
                  {w.label}
                </option>
              ))}
            </select>
          </div>
        </div>

        <div className="flex flex-wrap items-center justify-between gap-2">
          <p className="text-xs text-muted-foreground">
            {failures.repro !== undefined ? (
              <span className="text-destructive">Could not load the schedule: {failures.repro}</span>
            ) : repro === null ? (
              "Loading the schedule…"
            ) : repro.nextRunAt ? (
              <>
                Next check: <Time value={repro.nextRunAt} />
              </>
            ) : (
              "Not scheduled."
            )}
          </p>
          <Button type="submit" size="sm" disabled={busy || repro === null}>
            Save schedule
          </Button>
        </div>

        {repro && repro.results.length > 0 && (
          <ul className="divide-y rounded border text-xs">
            {repro.results.map((r) => (
              <li key={r.id} className="space-y-1 px-2.5 py-2">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <span className="font-semibold">{r.outputName}</span>
                    <Badge size="sm" tone="outline">{r.system}</Badge>
                    <Badge
                      size="sm"
                      tone={
                        r.status === "reproducible"
                          ? "success"
                          : r.status === "differs"
                            ? "warning"
                            : "danger"
                      }
                    >
                      {r.status}
                    </Badge>
                    <code className="text-muted-foreground">{r.commitId.slice(0, 12)}</code>
                  </div>
                  <Time value={r.checkedAt} />
                </div>
                {r.diffFiles.length > 0 && (
                  <p className="text-muted-foreground">
                    Differing files: {r.diffFiles.map((d) => `${d.path} (${d.kind})`).join(", ")}
                  </p>
                )}
              </li>
            ))}
          </ul>
        )}
      </form>

      {/* SCIP Code Intelligence */}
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
              {failures.scip !== undefined && (
                <span className="text-destructive">Could not load the index: {failures.scip} </span>
              )}
              Expose <code>scip.&lt;system&gt;.&lt;name&gt;</code> derivations that make an <code>index.scip</code>, or put{" "}
              <code>rust-analyzer</code> or <code>scip-typescript</code> in the default dev shell, for go-to-definition
              and cross-project links.
            </p>
          )}
          {scip?.message && (
            <p className="max-h-40 overflow-y-auto text-caption whitespace-pre-wrap text-muted-foreground">{scip.message}</p>
          )}
        </div>

        <form onSubmit={(e) => void handleAddScipOverride(e)} className="grid gap-2 sm:grid-cols-4">
          <Input
            value={pkgManager}
            onChange={(e) => setPkgManager(e.target.value)}
            placeholder="cargo / npm"
            aria-label="Package manager"
          />
          <Input
            value={pkgName}
            onChange={(e) => setPkgName(e.target.value)}
            placeholder="Package name"
            aria-label="Package name"
          />
          <Input
            value={targetProject}
            onChange={(e) => setTargetProject(e.target.value)}
            placeholder="owner/project"
            aria-label="Target Shelter project"
          />
          <Button type="submit" size="sm" variant="secondary" disabled={busy || !pkgName || !targetProject}>
            Add override
          </Button>
        </form>

        {scip && scip.packageMappings.length > 0 && (
          <ul className="max-h-64 divide-y overflow-y-auto rounded border text-xs">
            {scip.packageMappings.map((m) => (
              <li key={`${m.isOverride}:${m.manager}:${m.packageName}`} className="flex items-center justify-between px-2.5 py-1.5">
                <span>
                  <code>{m.manager}</code> / <strong>{m.packageName}</strong> →{" "}
                  {m.targetProjectPath === null ? "a project you can't read" : <code>{m.targetProjectPath}</code>}
                </span>
                {m.isOverride && (
                  <span className="flex items-center gap-1.5">
                    <Badge size="sm" tone="accent">override</Badge>
                    <Button
                      type="button"
                      variant="secondary"
                      size="sm"
                      disabled={busy}
                      aria-label={`Remove the override of ${m.packageName}`}
                      onClick={() => void handleRemoveScipOverride(m.manager, m.packageName)}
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

      {/* Scratch Runs */}
      <div className="space-y-2 rounded-md border p-3.5">
        <div>
          <h3 className="text-label font-semibold">Your scratch CI runs</h3>
          <p className="text-caption text-muted-foreground">
            Run <code>shl ci run [-r REV] [--effects]</code> from your working copy to test without
            creating commits on a bookmark. Open a run to read its log, edit its files, or delete it.
          </p>
        </div>

        {failures.scratch !== undefined ? (
          <p className="text-caption text-destructive">Could not load your runs: {failures.scratch}</p>
        ) : scratches === null ? (
          <p className="text-caption text-muted-foreground">Loading…</p>
        ) : scratches.length === 0 ? (
          <p className="text-caption text-muted-foreground">No active scratch runs.</p>
        ) : (
          <ul className="divide-y rounded border text-xs">
            {scratches.map((s) => (
              <li key={s.id} className="flex flex-wrap items-center gap-1.5 px-2.5 py-2">
                <a href={scratchHref(path, s.id)} className="font-semibold text-accent hover:underline">
                  Scratch #{s.id}
                </a>
                <ScratchStatus status={s.status} />
                {s.runEffects && <Badge size="sm" tone="warning">dry-run effects</Badge>}
                <code className="text-muted-foreground">{s.commitId.slice(0, 12)}</code>
                <span className="ms-auto text-muted-foreground">
                  <Time value={s.createdAt} />
                </span>
              </li>
            ))}
          </ul>
        )}
      </div>
    </SettingsSection>
  );
}
