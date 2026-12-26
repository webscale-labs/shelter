"use client";

import * as React from "react";
import {
  type ProjectReproducibilityView,
  projectReproducibility,
  updateReproducibilitySchedule,
} from "$/ci_repro";
import {
  type ScratchRunView,
  editAndRerunScratch,
  projectScratchRuns,
} from "$/ci_scratch";
import {
  type ScipProjectStatusView,
  scipProjectStatus,
  upsertScipPackageOverride,
} from "$/scip_index";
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
  const [scratches, setScratches] = React.useState<ScratchRunView[]>([]);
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

  // Scratch edit-and-rerun state
  const [editingScratchId, setEditingScratchId] = React.useState<number | null>(null);
  const [editFilePath, setEditFilePath] = React.useState("flake.nix");
  const [editContent, setEditContent] = React.useState("");

  const applyRepro = React.useCallback((r: ProjectReproducibilityView) => {
    setRepro(r);
    setReproEnabled(r.enabled);
    setOutputsSelector(r.outputsSelector);
    setHourUtc(String(r.hourUtc));
    setDayOfWeek(r.dayOfWeek == null ? "" : String(r.dayOfWeek));
  }, []);

  const reload = React.useCallback(() => {
    void Promise.all([
      projectReproducibility(path).then(applyRepro, () => {}),
      scipProjectStatus(path).then(setScip, () => {}),
      projectScratchRuns(path, 15).then(setScratches, () => {}),
    ]);
  }, [path, applyRepro]);

  React.useEffect(() => {
    reload();
  }, [reload]);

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

  const handleEditScratch = async (event: React.FormEvent) => {
    event.preventDefault();
    if (editingScratchId == null) return;
    setBusy(true);
    setError(null);
    setNotice(null);
    try {
      await editAndRerunScratch(path, editingScratchId, {
        filePath: editFilePath.trim(),
        content: editContent,
        runEffects: null,
      });
      setEditingScratchId(null);
      setEditContent("");
      setNotice("Created new scratch commit and queued re-run.");
      reload();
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
      description={
        <p className="text-caption text-muted-foreground">
          Opt into scheduled bit-for-bit trunk rebuilds, manage SCIP cross-project package links,
          and inspect or iterate on ephemeral scratch CI runs.
        </p>
      }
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
            {repro?.nextRunAt ? (
              <>
                Next check: <Time value={repro.nextRunAt} />
              </>
            ) : (
              "Not scheduled."
            )}
          </p>
          <Button type="submit" size="sm" disabled={busy}>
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
              files, {scip.symbolCount} symbols, source: {scip.source ?? "unknown"}).
            </p>
          ) : (
            <p className="text-caption text-muted-foreground">
              {scip?.message ??
                "Expose `scip.<system>.<name>` derivations in flake.nix to enable go-to-definition and cross-project links."}
            </p>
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
          <ul className="divide-y rounded border text-xs">
            {scip.packageMappings.map((m) => (
              <li key={`${m.manager}:${m.packageName}`} className="flex items-center justify-between px-2.5 py-1.5">
                <span>
                  <code>{m.manager}</code> / <strong>{m.packageName}</strong> →{" "}
                  <code>{m.targetProjectPath}</code>
                </span>
                {m.isOverride && <Badge size="sm" tone="accent">override</Badge>}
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
            creating commits on a bookmark.
          </p>
        </div>

        {scratches.length === 0 ? (
          <p className="text-caption text-muted-foreground">No active scratch runs.</p>
        ) : (
          <ul className="divide-y rounded border text-xs">
            {scratches.map((s) => (
              <li key={s.id} className="space-y-1.5 px-2.5 py-2">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <a href={scratchHref(path, s.id)} className="font-semibold text-accent hover:underline">
                      Scratch #{s.id}
                    </a>
                    <Badge
                      size="sm"
                      tone={
                        s.status === "passed"
                          ? "success"
                          : s.status === "queued" || s.status === "running" || s.status === "superseded"
                            ? "neutral"
                            : "danger"
                      }
                    >
                      {s.status}
                    </Badge>
                    {s.runEffects && <Badge size="sm" tone="warning">dry-run effects</Badge>}
                    <code className="text-muted-foreground">{s.commitId.slice(0, 12)}</code>
                  </div>
                  <Button
                    type="button"
                    size="sm"
                    variant="secondary"
                    onClick={() => {
                      setEditingScratchId(editingScratchId === s.id ? null : s.id);
                      setEditFilePath("flake.nix");
                    }}
                  >
                    {editingScratchId === s.id ? "Cancel edit" : "Edit & re-run"}
                  </Button>
                </div>

                <p className="text-muted-foreground">
                  Bring back: <code>{s.jjBringBackCommand}</code>
                </p>

                {editingScratchId === s.id && (
                  <form onSubmit={(e) => void handleEditScratch(e)} className="space-y-2 rounded border bg-secondary/40 p-2.5">
                    <Input
                      value={editFilePath}
                      onChange={(e) => setEditFilePath(e.target.value)}
                      placeholder="flake.nix"
                    />
                    <textarea
                      rows={6}
                      value={editContent}
                      onChange={(e) => setEditContent(e.target.value)}
                      placeholder="Updated file contents…"
                      className="w-full rounded border bg-background p-2 font-mono text-xs"
                    />
                    <Button type="submit" size="sm" disabled={busy || !editFilePath.trim()}>
                      Save scratch edit &amp; run again
                    </Button>
                  </form>
                )}

                {s.log && (
                  <details>
                    <summary className="cursor-pointer text-muted-foreground">Log output</summary>
                    <pre className="mt-1 max-h-48 overflow-auto rounded bg-secondary/70 p-2">{s.log}</pre>
                  </details>
                )}
              </li>
            ))}
          </ul>
        )}
      </div>
    </SettingsSection>
  );
}
