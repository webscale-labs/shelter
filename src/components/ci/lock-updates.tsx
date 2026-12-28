"use client";

import * as React from "react";

import {
  type LockUpdateCadence,
  type LockUpdateStatus,
  type LockUpdateTarget,
  lockUpdateStatus,
  saveLockUpdateSchedule,
  triggerLockUpdate,
} from "$/lock_update/schedule";
import { useLoad, useTask } from "@/components/requests";
import { SettingsSection } from "@/components/settings-nav";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { proposalHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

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

/** What `merge_refusal` in `lock_update/auto_merge.rs` asks for. */
const AUTO_MERGE =
  "Merge updates without a person if all checks pass and a CVE scan finds nothing new. "
  + "Only packages that this project's CI builds are scanned, not hosts, dev shells, or apps.";

function cadenceLabel(cadence: LockUpdateCadence): string {
  return CADENCES.find((c) => c.value === cadence)?.label ?? cadence;
}

type Schedule = Pick<LockUpdateStatus, "enabled" | "cadence" | "target" | "filterInputs" | "autoMerge">;

/** The lockfile updates of the project: the stored schedule, the edits of its form, and a run by hand. */
function useLockUpdates(path: string) {
  const { data: status, error: loadError, reload, setData: setStatus } = useLoad(() => lockUpdateStatus(path), [path]);
  const [edits, setEdits] = React.useState<Partial<Schedule>>({});
  const { running, error, run } = useTask();
  const [lastRun, setLastRun] = React.useState<{ message: string; proposalNumber: number | null } | null>(null);
  /** What the last save or run came to. */
  const [notice, setNotice] = React.useState<string | null>(null);
  const schedule = status && { ...status, ...edits };

  return {
    status,
    schedule,
    loadError,
    reload,
    lastRun,
    notice,
    saving: running.has("save"),
    updating: running.has("update"),
    error: error ?? (status ? loadError : null),
    edit: (change: Partial<Schedule>) => setEdits((all) => ({ ...all, ...change })),
    save: () =>
      run(async () => {
        if (!schedule) return;
        setNotice(null);
        const { enabled, cadence, target, filterInputs, autoMerge } = schedule;
        const stored = await saveLockUpdateSchedule({ path, enabled, cadence, target, filterInputs, autoMerge });
        setStatus(stored);
        setEdits({});
        setNotice(
          stored.enabled
            ? `Scheduled ${cadenceLabel(stored.cadence).toLowerCase()} lockfile update checks.`
            : "Disabled automatic lockfile updates.",
        );
      }, "save"),
    update: () =>
      run(async () => {
        if (!schedule) return;
        setLastRun(null);
        setNotice(null);
        const result = await triggerLockUpdate(path, schedule.target, schedule.filterInputs);
        setLastRun(result);
        setNotice(result.message);
        setEdits({});
        reload();
      }, "update"),
  };
}

/** The controls of the schedule, smaller in the card of the Flake page (`compact`). */
function ScheduleFields({ status, schedule, edit, compact = false }: {
  status: LockUpdateStatus;
  schedule: Schedule;
  edit: (change: Partial<Schedule>) => void;
  compact?: boolean;
}) {
  const label = "flex flex-col gap-1 text-caption text-muted-foreground";
  const control = cn(
    "border border-input bg-background text-foreground",
    compact ? "h-7 rounded px-2 text-caption" : "h-8 rounded-md px-2.5 text-label",
  );
  const check = cn("flex gap-2 text-foreground", !compact && "text-label");
  return (
    <>
      <label className={cn(check, "items-center")}>
        <input
          type="checkbox"
          checked={schedule.enabled}
          onChange={(event) => edit({ enabled: event.target.checked })}
          className="rounded border-input"
        />
        <span>Automatically check & open update proposals</span>
      </label>
      <div className={compact ? "contents" : "grid gap-3 sm:grid-cols-2"}>
        <label className={label}>
          <span>Cadence</span>
          <select
            value={schedule.cadence}
            onChange={(event) => edit({ cadence: event.target.value as LockUpdateCadence })}
            className={control}
          >
            {CADENCES.map(({ value, label }) => <option key={value} value={value}>{label}</option>)}
          </select>
        </label>
        {(!compact || (status.hasFlakeLock && status.hasTackLock)) && (
          <label className={label}>
            <span>Lockfile</span>
            <select
              value={schedule.target}
              onChange={(event) => edit({ target: event.target.value as LockUpdateTarget })}
              className={control}
            >
              {TARGETS.map(({ value, label }) => <option key={value} value={value}>{label}</option>)}
            </select>
          </label>
        )}
      </div>
      <label className={label}>
        <span>Filter inputs (optional)</span>
        <input
          type="text"
          value={schedule.filterInputs}
          onChange={(event) => edit({ filterInputs: event.target.value })}
          placeholder="e.g. nixpkgs, group:core"
          className={cn(control, "font-mono text-caption")}
        />
      </label>
      <label className={cn(check, "items-start")}>
        <input
          type="checkbox"
          checked={schedule.autoMerge}
          onChange={(event) => edit({ autoMerge: event.target.checked })}
          className={cn("rounded border-input", compact ? "mt-0.5" : "mt-1")}
        />
        <span>{AUTO_MERGE}</span>
      </label>
    </>
  );
}

/** The card on the Flake page: the state of the lockfile updates, and their controls for maintainers. */
export function LockUpdatesCard({ path }: { path: string }) {
  const { status, schedule, loadError, lastRun, error, saving, updating, edit, save, update } = useLockUpdates(path);

  if (!status || !schedule) {
    return loadError && (
      <Card className="flex flex-col gap-2.5 p-3">
        <h2 className="text-label font-bold text-foreground">Lockfile updates</h2>
        <p role="alert" className="text-caption text-destructive">The updates could not be loaded: {loadError}</p>
      </Card>
    );
  }
  if (!status.hasFlakeLock && !status.hasTackLock) return null;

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
            disabled={updating || !status.webCommitsAllowed}
            onClick={() => void update()}
            className="self-start"
          >
            {updating ? "Checking upstream…" : "Check & update inputs"}
          </Button>
        </div>
      )}

      {lastRun && (
        <div className="rounded-md border bg-card-muted p-2 text-caption">
          <p className="text-foreground">{lastRun.message}</p>
          {lastRun.proposalNumber !== null && (
            <p className="mt-1">
              <a
                href={proposalHref(path, lastRun.proposalNumber)}
                className="font-mono font-semibold text-primary hover:underline"
              >
                View proposal #{lastRun.proposalNumber} →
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
          <form
            onSubmit={(event) => {
              event.preventDefault();
              void save();
            }}
            className="mt-2 flex flex-col gap-2 rounded-md border bg-card-muted p-2.5"
          >
            <ScheduleFields status={status} schedule={schedule} edit={edit} compact />
            <Button type="submit" size="sm" disabled={saving} className="self-start">
              {saving ? "Saving…" : "Save schedule"}
            </Button>
          </form>
        </details>
      )}
    </Card>
  );
}

/** The section of the project settings with the schedule of the lockfile updates. */
export function LockUpdatesSettingsSection({ path }: { path: string }) {
  const { status, schedule, loadError, reload, lastRun, notice, error, saving, updating, edit, save, update } =
    useLockUpdates(path);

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
            disabled={updating || !status.webCommitsAllowed}
            onClick={() => void update()}
          >
            {updating ? "Checking…" : "Run update check now"}
          </Button>
        ) : undefined
      }
    >
      {/* Without the stored schedule, the form would offer to replace it with the defaults. */}
      {!status || !schedule ? (
        loadError === null ? (
          <p className="text-caption text-muted-foreground">Loading the schedule…</p>
        ) : (
          <div role="alert" className="flex flex-wrap items-center gap-2">
            <p className="text-caption text-destructive">The schedule could not be loaded: {loadError}</p>
            <Button type="button" size="sm" variant="secondary" onClick={reload}>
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
        <form
          onSubmit={(event) => {
            event.preventDefault();
            void save();
          }}
          className="flex max-w-xl flex-col gap-3"
        >
          {!status.webCommitsAllowed && (
            <p className="rounded-md border border-warning/40 bg-warning/10 px-3 py-2 text-caption text-foreground">
              Enable server-signed web commits in Trunk rules to let Shelter open automated lockfile
              update proposals.
            </p>
          )}
          <ScheduleFields status={status} schedule={schedule} edit={edit} />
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
            {lastRun && lastRun.proposalNumber !== null && (
              <a
                href={proposalHref(path, lastRun.proposalNumber)}
                className="font-mono text-caption font-semibold text-primary hover:underline"
              >
                Open #{lastRun.proposalNumber} →
              </a>
            )}
            {error && <span className="text-caption text-destructive">{error}</span>}
          </div>
        </form>
      )}
    </SettingsSection>
  );
}
