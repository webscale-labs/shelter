"use client";

import * as React from "react";

import {
  type LockUpdateCadence,
  type LockUpdateRunResult,
  type LockUpdateStatus,
  type LockUpdateTarget,
  lockUpdateStatus,
  saveLockUpdateSchedule,
  triggerLockUpdate,
} from "$/lock_update";
import { SettingsSection } from "@/components/settings-nav";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { errorMessage } from "@/components/problem";
import { proposalHref } from "@/lib/project-route";

const CADENCES: { value: LockUpdateCadence; label: string }[] = [
  { value: "daily", label: "Daily" },
  { value: "weekly", label: "Weekly" },
  { value: "monthly", label: "Monthly" },
];

const TARGETS: { value: LockUpdateTarget; label: string }[] = [
  { value: "auto", label: "Auto (Tack, else Flake)" },
  { value: "tack", label: "Tack (.tack/pins.lock.json)" },
  { value: "flake", label: "Flake (flake.lock)" },
];

/** What `merge_refusal` in `lock_update.rs` asks for. */
const AUTO_MERGE =
  "Merge updates without a person if all checks pass and a CVE scan finds nothing new. "
  + "Only packages that this project's CI builds are scanned, not hosts, dev shells, or apps.";

function cadenceLabel(cadence: LockUpdateCadence): string {
  return CADENCES.find((c) => c.value === cadence)?.label ?? cadence;
}

/**
 * Compact sidebar card on `/flake` showing lockfile update status, one-click update trigger,
 * active open lock-update proposal link, and inline schedule controls for maintainers.
 */
export function LockUpdatesCard({ path }: { path: string }) {
  const [status, setStatus] = React.useState<LockUpdateStatus | null>(null);
  const [running, setRunning] = React.useState(false);
  const [saving, setSaving] = React.useState(false);
  const [runResult, setRunResult] = React.useState<LockUpdateRunResult | null>(null);
  const [error, setError] = React.useState<string | null>(null);

  const [enabled, setEnabled] = React.useState(false);
  const [cadence, setCadence] = React.useState<LockUpdateCadence>("weekly");
  const [target, setTarget] = React.useState<LockUpdateTarget>("auto");
  const [filterInputs, setFilterInputs] = React.useState("");
  const [autoMerge, setAutoMerge] = React.useState(false);

  const applyStatus = React.useCallback((next: LockUpdateStatus) => {
    setStatus(next);
    setEnabled(next.enabled);
    setCadence(next.cadence);
    setTarget(next.target);
    setFilterInputs(next.filterInputs);
    setAutoMerge(next.autoMerge);
  }, []);

  React.useEffect(() => {
    let active = true;
    lockUpdateStatus(path).then(
      (res) => {
        if (active) applyStatus(res);
      },
      (err: unknown) => {
        if (active) setError(errorMessage(err));
      },
    );
    return () => {
      active = false;
    };
  }, [path, applyStatus]);

  if (!status) {
    return error && (
      <Card className="flex flex-col gap-2.5 p-3">
        <h2 className="text-label font-bold text-foreground">Lockfile updates</h2>
        <p role="alert" className="text-caption text-destructive">The updates could not be loaded: {error}</p>
      </Card>
    );
  }
  if (!status.hasFlakeLock && !status.hasTackLock) return null;

  const handleRunNow = () => {
    setRunning(true);
    setError(null);
    setRunResult(null);
    triggerLockUpdate(path, target, filterInputs).then(
      (res) => {
        setRunResult(res);
        setRunning(false);
        void lockUpdateStatus(path).then(applyStatus, (err: unknown) => setError(errorMessage(err)));
      },
      (err: unknown) => {
        setError(errorMessage(err));
        setRunning(false);
      },
    );
  };

  const handleSave = (event: React.FormEvent) => {
    event.preventDefault();
    setSaving(true);
    setError(null);
    saveLockUpdateSchedule({
      path,
      enabled,
      cadence,
      target,
      filterInputs,
      autoMerge,
    }).then(
      (res) => {
        applyStatus(res);
        setSaving(false);
      },
      (err: unknown) => {
        setError(errorMessage(err));
        setSaving(false);
      },
    );
  };

  return (
    <Card className="flex flex-col gap-2.5 p-3">
      <div className="flex items-center justify-between gap-2">
        <h2 className="text-label font-bold text-foreground">Lockfile updates</h2>
        <Badge tone={status.enabled ? "success" : "neutral"} size="sm">
          {status.enabled ? cadenceLabel(status.cadence) : "Manual"}
        </Badge>
      </div>

      {status.openProposalNumber !== null && (
        <p className="text-caption text-muted-foreground">
          Open update proposal:{" "}
          <a
            href={proposalHref(path, status.openProposalNumber)}
            className="font-mono font-semibold text-foreground hover:underline"
          >
            #{status.openProposalNumber}
          </a>
        </p>
      )}

      {status.lastRunAt !== null && (
        <p className="text-caption text-muted-foreground">
          <Time value={new Date(status.lastRunAt).toISOString()} prefix="Last checked" />
          {status.lastStatus === "error" && " · failed"}
          {status.lastStatus === "up_to_date" && " · up to date"}
        </p>
      )}

      {status.nextRunAt !== null && (
        <p className="text-caption text-muted-foreground">
          Next scheduled:{" "}
          <span className="font-mono text-foreground">
            {new Date(status.nextRunAt).toLocaleString()}
          </span>
        </p>
      )}

      {status.canMaintain && (
        <div className="flex flex-col gap-2">
          {!status.webCommitsAllowed && (
            <p className="text-caption text-warning">
              Server-signed commits are disabled in Trunk rules, so automated lockfile proposals cannot be opened.
            </p>
          )}
          <Button
            type="button"
            size="sm"
            variant="secondary"
            disabled={running || !status.webCommitsAllowed}
            onClick={handleRunNow}
            className="self-start"
          >
            {running ? "Checking upstream…" : "Check & update inputs"}
          </Button>
        </div>
      )}

      {runResult && (
        <div className="rounded-md border bg-card-muted p-2 text-caption">
          <p className="text-foreground">{runResult.message}</p>
          {runResult.proposalNumber !== null && (
            <p className="mt-1">
              <a
                href={proposalHref(path, runResult.proposalNumber)}
                className="font-mono font-semibold text-primary hover:underline"
              >
                View proposal #{runResult.proposalNumber} →
              </a>
            </p>
          )}
        </div>
      )}

      {error && <p className="text-caption text-destructive">{error}</p>}

      {status.canMaintain && (
        <details className="text-caption">
          <summary className="cursor-pointer text-muted-foreground hover:text-foreground">
            Schedule settings
          </summary>
          <form onSubmit={handleSave} className="mt-2 flex flex-col gap-2 rounded-md border bg-card-muted p-2.5">
            <label className="flex items-center gap-2 text-foreground">
              <input
                type="checkbox"
                checked={enabled}
                onChange={(e) => setEnabled(e.target.checked)}
                className="rounded border-input"
              />
              <span>Automatically check & open update proposals</span>
            </label>
            <label className="flex flex-col gap-1 text-muted-foreground">
              <span>Cadence</span>
              <select
                value={cadence}
                onChange={(e) => setCadence(e.target.value as LockUpdateCadence)}
                className="h-7 rounded border border-input bg-background px-2 text-caption text-foreground"
              >
                {CADENCES.map((c) => (
                  <option key={c.value} value={c.value}>
                    {c.label}
                  </option>
                ))}
              </select>
            </label>
            {status.hasFlakeLock && status.hasTackLock && (
              <label className="flex flex-col gap-1 text-muted-foreground">
                <span>Lockfile</span>
                <select
                  value={target}
                  onChange={(e) => setTarget(e.target.value as LockUpdateTarget)}
                  className="h-7 rounded border border-input bg-background px-2 text-caption text-foreground"
                >
                  {TARGETS.map((t) => (
                    <option key={t.value} value={t.value}>
                      {t.label}
                    </option>
                  ))}
                </select>
              </label>
            )}
            <label className="flex flex-col gap-1 text-muted-foreground">
              <span>Filter inputs (optional)</span>
              <input
                type="text"
                value={filterInputs}
                onChange={(e) => setFilterInputs(e.target.value)}
                placeholder="e.g. nixpkgs, group:core"
                className="h-7 rounded border border-input bg-background px-2 font-mono text-caption text-foreground"
              />
            </label>
            <label className="flex items-start gap-2 text-foreground">
              <input
                type="checkbox"
                checked={autoMerge}
                onChange={(e) => setAutoMerge(e.target.checked)}
                className="mt-0.5 rounded border-input"
              />
              <span>{AUTO_MERGE}</span>
            </label>
            <Button type="submit" size="sm" disabled={saving} className="self-start">
              {saving ? "Saving…" : "Save schedule"}
            </Button>
          </form>
        </details>
      )}
    </Card>
  );
}

/**
 * Project Settings section (`#lock-updates`) for configuring scheduled Nix lockfile updates.
 */
export function LockUpdatesSettingsSection({ path }: { path: string }) {
  const [status, setStatus] = React.useState<LockUpdateStatus | null>(null);
  const [enabled, setEnabled] = React.useState(false);
  const [cadence, setCadence] = React.useState<LockUpdateCadence>("weekly");
  const [target, setTarget] = React.useState<LockUpdateTarget>("auto");
  const [filterInputs, setFilterInputs] = React.useState("");
  const [autoMerge, setAutoMerge] = React.useState(false);
  const [saving, setSaving] = React.useState(false);
  const [running, setRunning] = React.useState(false);
  const [notice, setNotice] = React.useState<string | null>(null);
  const [runProposal, setRunProposal] = React.useState<number | null>(null);
  const [error, setError] = React.useState<string | null>(null);
  const [loadError, setLoadError] = React.useState<string | null>(null);
  const [attempt, setAttempt] = React.useState(0);

  const applyStatus = React.useCallback((next: LockUpdateStatus) => {
    setStatus(next);
    setEnabled(next.enabled);
    setCadence(next.cadence);
    setTarget(next.target);
    setFilterInputs(next.filterInputs);
    setAutoMerge(next.autoMerge);
  }, []);

  React.useEffect(() => {
    let active = true;
    setLoadError(null);
    lockUpdateStatus(path).then(
      (res) => {
        if (active) applyStatus(res);
      },
      (err: unknown) => {
        if (active) setLoadError(errorMessage(err));
      },
    );
    return () => {
      active = false;
    };
  }, [path, attempt, applyStatus]);

  const handleSave = (event: React.FormEvent) => {
    event.preventDefault();
    setSaving(true);
    setError(null);
    setNotice(null);
    saveLockUpdateSchedule({
      path,
      enabled,
      cadence,
      target,
      filterInputs,
      autoMerge,
    }).then(
      (res) => {
        applyStatus(res);
        setSaving(false);
        setNotice(
          res.enabled
            ? `Scheduled ${cadenceLabel(res.cadence).toLowerCase()} lockfile update checks.`
            : "Disabled automatic lockfile updates.",
        );
      },
      (err: unknown) => {
        setError(errorMessage(err));
        setSaving(false);
      },
    );
  };

  const handleRunNow = () => {
    setRunning(true);
    setError(null);
    setNotice(null);
    setRunProposal(null);
    triggerLockUpdate(path, target, filterInputs).then(
      (res) => {
        setRunning(false);
        setNotice(res.message);
        setRunProposal(res.proposalNumber);
        void lockUpdateStatus(path).then(applyStatus, (err: unknown) => setError(errorMessage(err)));
      },
      (err: unknown) => {
        setRunning(false);
        setError(errorMessage(err));
      },
    );
  };

  return (
    <SettingsSection
      id="lock-updates"
      title="Nix lockfile updates"
      description={
        <p className="text-caption text-muted-foreground">
          Updates of GitHub and Shelter inputs go into a single proposal.
        </p>
      }
      action={
        status && (status.hasFlakeLock || status.hasTackLock) ? (
          <Button
            type="button"
            variant="secondary"
            disabled={running || !status.webCommitsAllowed}
            onClick={handleRunNow}
          >
            {running ? "Checking…" : "Run update check now"}
          </Button>
        ) : undefined
      }
    >
      {/* Without the stored schedule, the form would offer to replace it with the defaults. */}
      {!status ? (
        loadError === null ? (
          <p className="text-caption text-muted-foreground">Loading the schedule…</p>
        ) : (
          <div role="alert" className="flex flex-wrap items-center gap-2">
            <p className="text-caption text-destructive">The schedule could not be loaded: {loadError}</p>
            <Button type="button" size="sm" variant="secondary" onClick={() => setAttempt((count) => count + 1)}>
              Try again
            </Button>
          </div>
        )
      ) : !status.hasFlakeLock && !status.hasTackLock ? (
        <p className="text-caption text-muted-foreground">
          No <span className="font-mono">.tack/pins.lock.json</span> or{" "}
          <span className="font-mono">flake.lock</span> on trunk.
        </p>
      ) : (
        <form onSubmit={handleSave} className="flex max-w-xl flex-col gap-3">
          {!status.webCommitsAllowed && (
            <p className="rounded-md border border-warning/40 bg-warning/10 px-3 py-2 text-caption text-foreground">
              Enable server-signed web commits in Trunk rules to let Shelter open automated lockfile
              update proposals.
            </p>
          )}
          <label className="flex items-center gap-2 text-label text-foreground">
            <input
              type="checkbox"
              checked={enabled}
              onChange={(e) => setEnabled(e.target.checked)}
              className="rounded border-input"
            />
            <span>Enable scheduled lockfile update proposals</span>
          </label>
          <div className="grid gap-3 sm:grid-cols-2">
            <label className="flex flex-col gap-1 text-caption text-muted-foreground">
              <span>Schedule cadence</span>
              <select
                value={cadence}
                onChange={(e) => setCadence(e.target.value as LockUpdateCadence)}
                className="h-8 rounded-md border border-input bg-background px-2.5 text-label text-foreground"
              >
                {CADENCES.map((c) => (
                  <option key={c.value} value={c.value}>
                    {c.label}
                  </option>
                ))}
              </select>
            </label>
            <label className="flex flex-col gap-1 text-caption text-muted-foreground">
              <span>Lockfile target</span>
              <select
                value={target}
                onChange={(e) => setTarget(e.target.value as LockUpdateTarget)}
                className="h-8 rounded-md border border-input bg-background px-2.5 text-label text-foreground"
              >
                {TARGETS.map((t) => (
                  <option key={t.value} value={t.value}>
                    {t.label}
                  </option>
                ))}
              </select>
            </label>
          </div>
          <label className="flex flex-col gap-1 text-caption text-muted-foreground">
            <span>Input / Tack group filter (leave blank for all eligible inputs)</span>
            <input
              type="text"
              value={filterInputs}
              onChange={(e) => setFilterInputs(e.target.value)}
              placeholder="nixpkgs, home-manager, group:core"
              className="h-8 rounded-md border border-input bg-background px-2.5 font-mono text-caption text-foreground"
            />
          </label>
          <label className="flex items-start gap-2 text-label text-foreground">
            <input
              type="checkbox"
              checked={autoMerge}
              onChange={(e) => setAutoMerge(e.target.checked)}
              className="mt-1 rounded border-input"
            />
            <span>{AUTO_MERGE}</span>
          </label>
          {(status.openProposalNumber !== null || status.lastRunAt !== null) && (
            <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-caption text-muted-foreground">
              {status.openProposalNumber !== null && (
                <span>
                  Active proposal:{" "}
                  <a
                    href={proposalHref(path, status.openProposalNumber)}
                    className="font-mono font-semibold text-foreground hover:underline"
                  >
                    #{status.openProposalNumber}
                  </a>
                </span>
              )}
              {status.lastRunAt !== null && (
                <Time value={new Date(status.lastRunAt).toISOString()} prefix="Last run" />
              )}
              {status.lastMessage && status.lastMessage !== notice && <span>{status.lastMessage}</span>}
            </div>
          )}
          <div className="flex flex-wrap items-center gap-2">
            <Button type="submit" disabled={saving}>
              {saving ? "Saving…" : "Save schedule"}
            </Button>
            {notice && <span className="text-caption text-foreground">{notice}</span>}
            {runProposal !== null && (
              <a
                href={proposalHref(path, runProposal)}
                className="font-mono text-caption font-semibold text-primary hover:underline"
              >
                Open #{runProposal} →
              </a>
            )}
            {error && <span className="text-caption text-destructive">{error}</span>}
          </div>
        </form>
      )}
    </SettingsSection>
  );
}
