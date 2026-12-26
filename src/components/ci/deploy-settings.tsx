"use client";

import * as React from "react";
import {
  type EffectRunView,
  projectEffects,
  retryProjectEffect,
} from "$/ci_effects";
import {
  type CiScheduleSummary,
  projectCiSchedules,
  setCiScheduleEnabled,
} from "$/ci_schedules";
import {
  type DeployHostEntry,
  type ProjectDeploySettingsView,
  type ProjectSshCaView,
  projectDeploySettings,
  projectSshCa,
  revokeProjectSshCa,
  rotateProjectSshCa,
  updateProjectDeploySettings,
} from "$/ssh_ca";
import { errorMessage } from "@/components/problem";
import { SettingsSection } from "@/components/settings-nav";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";

export function DeploySettingsSection({ path }: { path: string }) {
  const [ca, setCa] = React.useState<ProjectSshCaView | null>(null);
  const [settings, setSettings] = React.useState<ProjectDeploySettingsView | null>(null);
  const [effects, setEffects] = React.useState<EffectRunView[]>([]);
  const [schedules, setSchedules] = React.useState<CiScheduleSummary[]>([]);
  const [error, setError] = React.useState<string | null>(null);
  const [savedNotice, setSavedNotice] = React.useState<string | null>(null);
  const [busy, setBusy] = React.useState(false);

  // Editable deploy settings form state
  const [bookmarksText, setBookmarksText] = React.useState("main");
  const [principalsText, setPrincipalsText] = React.useState("");
  const [knownHosts, setKnownHosts] = React.useState("");
  const [deployHosts, setDeployHosts] = React.useState<DeployHostEntry[]>([]);
  const [newDeployHost, setNewDeployHost] = React.useState("");
  const [newDeployPrivate, setNewDeployPrivate] = React.useState(false);
  const [timeoutSecs, setTimeoutSecs] = React.useState("600");
  const [dryRunSshEnabled, setDryRunSshEnabled] = React.useState(false);
  const [dryRunPrincipalsText, setDryRunPrincipalsText] = React.useState("");

  const applySettings = React.useCallback((s: ProjectDeploySettingsView) => {
    setSettings(s);
    setBookmarksText(s.deployBookmarks.join(", "));
    setPrincipalsText(s.sshPrincipals.join(", "));
    setKnownHosts(s.knownHosts);
    setDeployHosts(s.allowedDeployHosts);
    setTimeoutSecs(String(s.effectTimeoutSecs));
    setDryRunSshEnabled(s.dryRunSshEnabled);
    setDryRunPrincipalsText(s.dryRunSshPrincipals.join(", "));
  }, []);

  const reload = React.useCallback(() => {
    void Promise.all([
      projectSshCa(path).then(setCa, () => {}),
      projectDeploySettings(path).then(applySettings, () => {}),
      projectEffects(path, null, null, 20).then(setEffects, () => {}),
      projectCiSchedules(path).then(setSchedules, () => {}),
    ]);
  }, [path, applySettings]);

  React.useEffect(() => {
    reload();
  }, [reload]);

  const handleRotateCa = async (revokePrevious: boolean) => {
    setBusy(true);
    setError(null);
    try {
      const updated = await rotateProjectSshCa(path, revokePrevious);
      setCa(updated);
    } catch (err: unknown) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const handleRevokeCa = async (fingerprint: string) => {
    setBusy(true);
    setError(null);
    try {
      const updated = await revokeProjectSshCa(path, fingerprint);
      setCa(updated);
    } catch (err: unknown) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const handleAddDeployHost = () => {
    const h = newDeployHost.trim().toLowerCase();
    if (!h) return;
    setDeployHosts((prev) => {
      const rest = prev.filter((item) => item.host !== h);
      return [...rest, { host: h, allowPrivate: newDeployPrivate }];
    });
    setNewDeployHost("");
    setNewDeployPrivate(false);
  };

  const handleRemoveDeployHost = (host: string) => {
    setDeployHosts((prev) => prev.filter((item) => item.host !== host));
  };

  const handleSaveSettings = async (event: React.FormEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(null);
    setSavedNotice(null);
    try {
      const splitList = (raw: string) =>
        raw
          .split(/[,\s]+/)
          .map((s) => s.trim())
          .filter(Boolean);
      const parsedTimeout = Number.parseInt(timeoutSecs, 10);
      const updated = await updateProjectDeploySettings(path, {
        deployBookmarks: splitList(bookmarksText),
        sshPrincipals: splitList(principalsText),
        knownHosts,
        allowedDeployHosts: deployHosts,
        effectTimeoutSecs: Number.isFinite(parsedTimeout) ? parsedTimeout : 600,
        dryRunSshEnabled,
        dryRunSshPrincipals: splitList(dryRunPrincipalsText),
      });
      applySettings(updated);
      setSavedNotice("Deploy settings saved.");
    } catch (err: unknown) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const handleRetryEffect = async (jobId: number) => {
    setBusy(true);
    setError(null);
    try {
      await retryProjectEffect(path, jobId);
      reload();
    } catch (err: unknown) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const handleToggleSchedule = async (scheduleId: number, enabled: boolean) => {
    setBusy(true);
    setError(null);
    try {
      const updated = await setCiScheduleEnabled(path, scheduleId, enabled);
      setSchedules(updated);
    } catch (err: unknown) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <SettingsSection
      id="deploy"
      title="Deploy & effects"
      description={
        <p className="text-caption text-muted-foreground">
          Configure the per-project SSH certificate authority, Hercules CI effect targets, and
          schedules. Short-lived SSH certificates stay in a host-side agent and never enter the VM.
        </p>
      }
    >
      {error && (
        <p role="alert" className="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-caption text-destructive">
          {error}
        </p>
      )}
      {savedNotice && (
        <p className="rounded-md border border-border bg-secondary/50 px-3 py-2 text-caption">
          {savedNotice}
        </p>
      )}

      {/* Per-project SSH CA */}
      {ca && (
        <div className="space-y-3 rounded-md border p-3.5">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div>
              <h3 className="text-label font-semibold">Project SSH certificate authority</h3>
              <p className="text-caption text-muted-foreground">
                Add this public key to <code>TrustedUserCAKeys</code> on deploy targets. Active
                fingerprint: <code>{ca.activeFingerprint}</code>
              </p>
            </div>
            <div className="flex gap-2">
              <Button type="button" size="sm" variant="secondary" disabled={busy} onClick={() => void handleRotateCa(false)}>
                Rotate CA key
              </Button>
              <Button type="button" size="sm" variant="destructive" disabled={busy} onClick={() => void handleRotateCa(true)}>
                Rotate &amp; revoke old
              </Button>
            </div>
          </div>

          <pre className="overflow-x-auto rounded bg-secondary/70 p-2.5 text-xs">{ca.nixosSnippet}</pre>

          {ca.keys.length > 1 && (
            <div className="space-y-1.5">
              <p className="text-caption font-medium">CA key history</p>
              <ul className="divide-y rounded border text-xs">
                {ca.keys.map((k) => (
                  <li key={k.fingerprint} className="flex flex-wrap items-center justify-between gap-2 px-2.5 py-1.5">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <code>{k.fingerprint}</code>
                      {k.active && <Badge size="sm" tone="success">active</Badge>}
                      {k.retiredAt && !k.revokedAt && <Badge size="sm" tone="neutral">retired</Badge>}
                      {k.revokedAt && <Badge size="sm" tone="danger">revoked</Badge>}
                    </div>
                    {!k.revokedAt && (
                      <Button type="button" size="sm" variant="ghost" disabled={busy} onClick={() => void handleRevokeCa(k.fingerprint)}>
                        Revoke
                      </Button>
                    )}
                  </li>
                ))}
              </ul>
            </div>
          )}
        </div>
      )}

      {/* Deploy settings form */}
      <form onSubmit={(e) => void handleSaveSettings(e)} className="space-y-3 rounded-md border p-3.5">
        <h3 className="text-label font-semibold">Effect &amp; deploy configuration</h3>

        <div className="grid gap-3 sm:grid-cols-2">
          <div className="space-y-1">
            <Label htmlFor="deploy-bookmarks">Deploy bookmarks (comma-separated)</Label>
            <Input
              id="deploy-bookmarks"
              value={bookmarksText}
              onChange={(e) => setBookmarksText(e.target.value)}
              placeholder="main, staging"
            />
            <p className="text-xs text-muted-foreground">
              Changes to deploy bookmarks are recorded in the project audit log.
            </p>
          </div>
          <div className="space-y-1">
            <Label htmlFor="ssh-principals">SSH certificate principals</Label>
            <Input
              id="ssh-principals"
              value={principalsText}
              onChange={(e) => setPrincipalsText(e.target.value)}
              placeholder="deploy, root"
            />
          </div>
        </div>

        <div className="space-y-1">
          <Label htmlFor="deploy-timeout">Effect timeout (seconds, 60–3600)</Label>
          <Input
            id="deploy-timeout"
            type="number"
            min={60}
            max={3600}
            value={timeoutSecs}
            onChange={(e) => setTimeoutSecs(e.target.value)}
          />
        </div>

        <div className="space-y-1.5">
          <Label>Allowed deploy hosts (egress allowlist)</Label>
          <div className="flex flex-wrap items-center gap-2">
            <Input
              value={newDeployHost}
              onChange={(e) => setNewDeployHost(e.target.value)}
              placeholder="prod.example.com:22 or node.tailnet.ts.net:22"
              className="min-w-0 flex-1"
            />
            {settings?.canAllowPrivate && (
              <label className="flex items-center gap-1.5 text-xs">
                <input
                  type="checkbox"
                  checked={newDeployPrivate}
                  onChange={(e) => setNewDeployPrivate(e.target.checked)}
                />
                Allow private / LAN / Tailscale
              </label>
            )}
            <Button type="button" size="sm" variant="secondary" onClick={handleAddDeployHost}>
              Add host
            </Button>
          </div>
          {deployHosts.length > 0 && (
            <ul className="divide-y rounded border text-xs">
              {deployHosts.map((h) => (
                <li key={h.host} className="flex items-center justify-between px-2.5 py-1.5">
                  <div className="flex items-center gap-2">
                    <code>{h.host}</code>
                    {h.allowPrivate && <Badge size="sm" tone="warning">private allowed</Badge>}
                  </div>
                  <Button type="button" size="sm" variant="ghost" onClick={() => handleRemoveDeployHost(h.host)}>
                    Remove
                  </Button>
                </li>
              ))}
            </ul>
          )}
        </div>

        <div className="space-y-1">
          <Label htmlFor="known-hosts">Target SSH known_hosts</Label>
          <textarea
            id="known-hosts"
            rows={4}
            value={knownHosts}
            onChange={(e) => setKnownHosts(e.target.value)}
            placeholder="prod.example.com ssh-ed25519 AAAAC3..."
            className="w-full rounded-md border bg-background px-2.5 py-1.5 font-mono text-xs"
          />
        </div>

        <div className="space-y-2 rounded border border-dashed p-2.5">
          <label className="flex items-center gap-2 text-xs font-medium">
            <input
              type="checkbox"
              checked={dryRunSshEnabled}
              onChange={(e) => setDryRunSshEnabled(e.target.checked)}
            />
            Allow scratch-run SSH dry-activate (off by default)
          </label>
          {dryRunSshEnabled && (
            <div className="space-y-1">
              <Label htmlFor="dry-run-principals">Dry-run SSH principals</Label>
              <Input
                id="dry-run-principals"
                value={dryRunPrincipalsText}
                onChange={(e) => setDryRunPrincipalsText(e.target.value)}
                placeholder="deploy-dryrun"
              />
            </div>
          )}
        </div>

        <Button type="submit" disabled={busy}>
          Save deploy settings
        </Button>
      </form>

      {/* Recent effect runs */}
      <div className="space-y-2">
        <h3 className="text-label font-semibold">Recent effect runs</h3>
        {effects.length === 0 ? (
          <p className="text-caption text-muted-foreground">No Hercules CI effect runs recorded yet.</p>
        ) : (
          <ul className="divide-y rounded-md border">
            {effects.map((run) => (
              <li key={run.id} className="space-y-1.5 px-3.5 py-2.5 text-caption">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <span className="font-semibold">{run.effectName}</span>
                    <Badge
                      size="sm"
                      tone={
                        run.status === "passed"
                          ? "success"
                          : run.status === "superseded" || run.status === "queued"
                            ? "neutral"
                            : "danger"
                      }
                    >
                      {run.status}
                    </Badge>
                    {run.bookmark && <Badge size="sm" tone="outline">{run.bookmark}</Badge>}
                    <code className="text-xs text-muted-foreground">{run.commitId.slice(0, 12)}</code>
                    {run.result && (
                      <span className="text-xs text-muted-foreground">
                        {(run.result.durationMs / 1000).toFixed(1)}s
                      </span>
                    )}
                  </div>
                  {(run.status === "failed" || run.status === "timed_out" || run.status === "error") && (
                    <Button type="button" size="sm" variant="secondary" disabled={busy} onClick={() => void handleRetryEffect(run.id)}>
                      Retry
                    </Button>
                  )}
                </div>

                {run.result && run.result.entersVmSecrets.length > 0 && (
                  <p className="text-xs font-medium text-amber-600 dark:text-amber-400">
                    Warning: file secret(s) entered the VM: {run.result.entersVmSecrets.join(", ")}
                  </p>
                )}

                {run.result && (run.result.hostsUsed.length > 0 || run.result.secretsUsed.length > 0 || run.result.sshSignCount > 0) && (
                  <p className="text-xs text-muted-foreground">
                    {run.result.hostsUsed.length > 0 && <>Hosts: {run.result.hostsUsed.join(", ")}. </>}
                    {run.result.secretsUsed.length > 0 && <>Secrets: {run.result.secretsUsed.join(", ")}. </>}
                    {run.result.sshSignCount > 0 && <>SSH signs: {run.result.sshSignCount}.</>}
                  </p>
                )}

                {run.log && (
                  <details className="text-xs">
                    <summary className="cursor-pointer text-muted-foreground">Log output</summary>
                    <pre className="mt-1 max-h-60 overflow-auto rounded bg-secondary/70 p-2">{run.log}</pre>
                  </details>
                )}
              </li>
            ))}
          </ul>
        )}
      </div>

      {/* Shared CI schedules */}
      {schedules.length > 0 && (
        <div className="space-y-2">
          <h3 className="text-label font-semibold">CI schedules</h3>
          <ul className="divide-y rounded-md border text-caption">
            {schedules.map((s) => (
              <li key={s.id} className="flex flex-wrap items-center justify-between gap-2 px-3.5 py-2">
                <div>
                  <span className="font-medium">{s.targetName}</span>{" "}
                  <Badge size="sm" tone="neutral">{s.kind}</Badge>
                  {s.lastStatus && (
                    <span className="ml-2 text-xs text-muted-foreground">last: {s.lastStatus}</span>
                  )}
                  {s.nextRunAt && (
                    <span className="ml-2 text-xs text-muted-foreground">
                      next: <Time value={s.nextRunAt} />
                    </span>
                  )}
                </div>
                <Button
                  type="button"
                  size="sm"
                  variant="secondary"
                  disabled={busy}
                  onClick={() => void handleToggleSchedule(s.id, !s.enabled)}
                >
                  {s.enabled ? "Disable" : "Enable"}
                </Button>
              </li>
            ))}
          </ul>
        </div>
      )}
    </SettingsSection>
  );
}
