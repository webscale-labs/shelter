"use client";

import * as React from "react";
import { TreatServerError } from "@treatjs/client";
import { projectCiSchedules, setCiScheduleEnabled } from "$/ci_schedules";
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
import { EffectRunList, useEffectRuns } from "@/components/ci/flake-effects";
import { errorMessage } from "@/components/problem";
import { useLoad, useTask } from "@/components/requests";
import { SettingsError, SettingsSection } from "@/components/settings-nav";
import { Time } from "@/components/time";
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle, AlertDialogTrigger } from "@/components/ui/alert-dialog";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { splitList } from "@/lib/format";

/** What the last time of a schedule came to (`last_status` in `ci_schedules.rs`). */
const SCHEDULE_STATUS: Record<string, string> = {
  queued: "queued",
  still_running: "skipped, because the run before it had not ended",
  no_passed_build: "skipped, because no build of trunk has passed",
  no_runner: "skipped, because no CI runner has the system",
  invalid_when: "never runs: its time is not valid",
  error: "could not be started",
};

export function DeploySettingsSection({ path }: { path: string }) {
  const ca = useLoad(() => projectSshCa(path), [path]);
  const settings = useLoad(() => projectDeploySettings(path), [path]);
  const schedules = useLoad(() => projectCiSchedules(path), [path]);
  const effects = useEffectRuns(path);
  const { busy: changing, error, run } = useTask();
  const saving = useTask();
  const busy = changing || saving.busy;

  return (
    <SettingsSection
      id="deploy"
      title="Deploy & effects"
      description={
        <p className="text-caption text-muted-foreground">SSH certificates of deployments never enter the VM.</p>
      }
    >
      {error && <SettingsError>{error}</SettingsError>}
      {ca.error && <SettingsError>The SSH certificate authority could not be loaded: {ca.error}</SettingsError>}
      {settings.error && <SettingsError>The deploy settings could not be loaded: {settings.error}</SettingsError>}
      {schedules.error && <SettingsError>The schedules could not be loaded: {schedules.error}</SettingsError>}

      {ca.data && (
        <SshCa
          ca={ca.data}
          busy={busy}
          onRotate={(revokePrevious) => void run(async () => ca.setData(await rotateProjectSshCa(path, revokePrevious)))}
          onRevoke={(fingerprint) => void run(async () => ca.setData(await revokeProjectSshCa(path, fingerprint)))}
        />
      )}
      {settings.data && (
        <DeployForm
          path={path}
          settings={settings.data}
          busy={busy}
          error={saving.error}
          run={saving.run}
          onSaved={settings.setData}
        />
      )}

      <div className="space-y-2">
        <h3 className="text-label font-semibold">Recent effect runs</h3>
        {effects.error !== null ? (
          <p role="alert" className="text-caption text-destructive">
            The effect runs could not be loaded: {effects.error}
          </p>
        ) : effects.runs === undefined ? (
          <p className="text-caption text-muted-foreground">Loading the effect runs…</p>
        ) : effects.runs.length === 0 ? (
          <p className="text-caption text-muted-foreground">No effect has run yet.</p>
        ) : (
          <EffectRunList path={path} runs={effects.runs} />
        )}
      </div>

      {schedules.data && schedules.data.length > 0 && (
        <div className="space-y-2">
          <h3 className="text-label font-semibold">CI schedules</h3>
          <ul className="divide-y rounded-md border text-caption">
            {schedules.data.map((schedule) => (
              <li key={schedule.id} className="flex flex-wrap items-center justify-between gap-2 px-3.5 py-2">
                <div>
                  <span className="font-medium">{schedule.targetName}</span>{" "}
                  <Badge size="sm" tone="neutral">{schedule.kind === "hercules_effect" ? "effect" : schedule.kind}</Badge>{" "}
                  {schedule.targetSystem && <span className="text-xs text-muted-foreground">{schedule.targetSystem}</span>}
                  {schedule.lastStatus && (
                    <span className="ml-2 text-xs text-muted-foreground">
                      last: {SCHEDULE_STATUS[schedule.lastStatus] ?? schedule.lastStatus}
                    </span>
                  )}
                  {schedule.nextRunAt && (
                    <span className="ml-2 text-xs text-muted-foreground">
                      next: <Time value={schedule.nextRunAt} />
                    </span>
                  )}
                </div>
                <Button
                  type="button"
                  size="sm"
                  variant="secondary"
                  disabled={busy}
                  onClick={() => void run(async () => {
                    schedules.setData(await setCiScheduleEnabled(path, schedule.id, !schedule.enabled));
                  })}
                >
                  {schedule.enabled ? "Disable" : "Enable"}
                </Button>
              </li>
            ))}
          </ul>
        </div>
      )}
    </SettingsSection>
  );
}

/** The certificate authority that signs the deployments' SSH certificates, with the keys it had. */
function SshCa({ ca, busy, onRotate, onRevoke }: {
  ca: ProjectSshCaView;
  busy: boolean;
  onRotate: (revokePrevious: boolean) => void;
  onRevoke: (fingerprint: string) => void;
}) {
  const [revoking, setRevoking] = React.useState(false);
  return (
    <div className="space-y-3 rounded-md border p-3.5">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="min-w-0">
          <h3 className="text-label font-semibold">Project SSH certificate authority</h3>
          <p className="text-caption text-muted-foreground">
            For the NixOS configuration of the deploy hosts. Fingerprint: <code className="break-all">{ca.activeFingerprint}</code>
          </p>
        </div>
        <div className="flex gap-2">
          <Button type="button" size="sm" variant="secondary" disabled={busy} onClick={() => onRotate(false)}>
            Rotate CA key
          </Button>
          <AlertDialog open={revoking} onOpenChange={setRevoking}>
            <AlertDialogTrigger render={<Button size="sm" variant="destructive" disabled={busy} />}>
              Rotate &amp; revoke old…
            </AlertDialogTrigger>
            <AlertDialogContent>
              <AlertDialogHeader>
                <AlertDialogTitle>Rotate and revoke the old key?</AlertDialogTitle>
                <AlertDialogDescription>
                  Deployments fail until every deploy host trusts the new key.
                </AlertDialogDescription>
              </AlertDialogHeader>
              <AlertDialogFooter>
                <AlertDialogCancel>Cancel</AlertDialogCancel>
                <AlertDialogAction onClick={() => {
                  setRevoking(false);
                  onRotate(true);
                }}>Rotate &amp; revoke</AlertDialogAction>
              </AlertDialogFooter>
            </AlertDialogContent>
          </AlertDialog>
        </div>
      </div>

      <pre className="overflow-x-auto rounded bg-secondary/70 p-2.5 text-xs">{ca.nixosSnippet}</pre>

      {ca.keys.length > 1 && (
        <div className="space-y-1.5">
          <p className="text-caption font-medium">CA key history</p>
          <ul className="divide-y rounded border text-xs">
            {ca.keys.map((key) => (
              <li key={key.fingerprint} className="flex flex-wrap items-center justify-between gap-2 px-2.5 py-1.5">
                <div className="flex flex-wrap items-center gap-1.5">
                  <code className="break-all">{key.fingerprint}</code>
                  {key.active && <Badge size="sm" tone="success">active</Badge>}
                  {key.retiredAt && !key.revokedAt && <Badge size="sm" tone="neutral">retired</Badge>}
                  {key.revokedAt && <Badge size="sm" tone="danger">revoked</Badge>}
                </div>
                {!key.revokedAt && (
                  <Button type="button" size="sm" variant="ghost" disabled={busy} onClick={() => onRevoke(key.fingerprint)}>
                    Revoke
                  </Button>
                )}
              </li>
            ))}
          </ul>
        </div>
      )}
    </div>
  );
}

type DeployFields = {
  bookmarks: string;
  principals: string;
  knownHosts: string;
  hosts: DeployHostEntry[];
  timeoutSecs: string;
  dryRunSsh: boolean;
  dryRunPrincipals: string;
};

/** The stored settings as the form has them. */
function formFields(settings: ProjectDeploySettingsView): DeployFields {
  return {
    bookmarks: settings.deployBookmarks.join(", "),
    principals: settings.sshPrincipals.join(", "),
    knownHosts: settings.knownHosts,
    hosts: settings.allowedDeployHosts,
    timeoutSecs: String(settings.effectTimeoutSecs),
    dryRunSsh: settings.dryRunSshEnabled,
    dryRunPrincipals: settings.dryRunSshPrincipals.join(", "),
  };
}

function DeployForm({ path, settings, busy, error, run, onSaved }: {
  path: string;
  settings: ProjectDeploySettingsView;
  /** Whether anything in the section runs. */
  busy: boolean;
  error: string | null;
  run: (save: () => Promise<void>) => Promise<void>;
  onSaved: (settings: ProjectDeploySettingsView) => void;
}) {
  const [edits, setEdits] = React.useState<Partial<DeployFields>>({});
  const form = { ...formFields(settings), ...edits };
  const [newHost, setNewHost] = React.useState("");
  const [newHostPrivate, setNewHostPrivate] = React.useState(false);
  const [saved, setSaved] = React.useState(false);
  /** What the server says of the unreviewed commits on a new deploy bookmark, to confirm. */
  const [unreviewed, setUnreviewed] = React.useState<string | null>(null);

  const addHost = () => {
    const host = newHost.trim().toLowerCase();
    if (!host) return;
    setEdits({
      ...edits,
      hosts: [...form.hosts.filter((item) => item.host !== host), { host, allowPrivate: newHostPrivate }],
    });
    setNewHost("");
    setNewHostPrivate(false);
  };

  const save = (acceptUnreviewed: boolean) =>
    run(async () => {
      setUnreviewed(null);
      setSaved(false);
      const timeout = Number.parseInt(form.timeoutSecs, 10);
      try {
        onSaved(await updateProjectDeploySettings(path, {
          opened: settings,
          acceptUnreviewed,
          deployBookmarks: splitList(form.bookmarks),
          sshPrincipals: splitList(form.principals),
          knownHosts: form.knownHosts,
          allowedDeployHosts: form.hosts,
          effectTimeoutSecs: Number.isFinite(timeout) ? timeout : 600,
          dryRunSshEnabled: form.dryRunSsh,
          dryRunSshPrincipals: splitList(form.dryRunPrincipals),
        }));
        setEdits({});
        setSaved(true);
      } catch (failure) {
        if (!(failure instanceof TreatServerError && failure.code === "confirm-unreviewed")) throw failure;
        setUnreviewed(errorMessage(failure));
      }
    });

  return (
    <>
      <form
        onSubmit={(event) => {
          event.preventDefault();
          void save(false);
        }}
        className="space-y-3 rounded-md border p-3.5"
      >
        <h3 className="text-label font-semibold">Effect &amp; deploy configuration</h3>

        <div className="grid gap-3 sm:grid-cols-2">
          <div className="space-y-1">
            <Label htmlFor="deploy-bookmarks">Deploy bookmarks (comma-separated)</Label>
            <Input
              id="deploy-bookmarks"
              value={form.bookmarks}
              onChange={(event) => setEdits({ ...edits, bookmarks: event.target.value })}
              placeholder="main, staging"
            />
            <p className="text-xs text-muted-foreground">
              Whoever may push the default bookmark can deploy by moving one of these.
            </p>
          </div>
          <div className="space-y-1">
            <Label htmlFor="ssh-principals">SSH certificate principals</Label>
            <Input
              id="ssh-principals"
              value={form.principals}
              onChange={(event) => setEdits({ ...edits, principals: event.target.value })}
              placeholder="deploy"
            />
            <p className="text-xs text-muted-foreground">
              Without any, deployments get no certificate.
            </p>
          </div>
        </div>

        <div className="space-y-1">
          <Label htmlFor="deploy-timeout">Effect timeout (seconds, 60–3600)</Label>
          <Input
            id="deploy-timeout"
            type="number"
            min={60}
            max={3600}
            value={form.timeoutSecs}
            onChange={(event) => setEdits({ ...edits, timeoutSecs: event.target.value })}
          />
        </div>

        <div className="space-y-1.5">
          <Label htmlFor="deploy-host">Allowed deploy hosts</Label>
          <p className="text-xs text-muted-foreground">
            Effects reach only these hosts and those of the project&apos;s secrets. Default ports: 22, 80, 443.
          </p>
          <div className="flex flex-wrap items-center gap-2">
            <Input
              id="deploy-host"
              value={newHost}
              onChange={(event) => setNewHost(event.target.value)}
              placeholder="prod.example.com:22 or node.tailnet.ts.net:22"
              className="min-w-0 flex-1 max-sm:basis-full"
            />
            {settings.canAllowPrivate && (
              <label className="flex items-center gap-1.5 text-xs">
                <input
                  type="checkbox"
                  checked={newHostPrivate}
                  onChange={(event) => setNewHostPrivate(event.target.checked)}
                />
                Allow private / LAN / Tailscale
              </label>
            )}
            <Button type="button" size="sm" variant="secondary" onClick={addHost}>
              Add host
            </Button>
          </div>
          {form.hosts.length > 0 && (
            <ul className="divide-y rounded border text-xs">
              {form.hosts.map(({ host, allowPrivate }) => (
                <li key={host} className="flex items-center justify-between px-2.5 py-1.5">
                  <div className="flex items-center gap-2">
                    <code>{host}</code>
                    {allowPrivate && <Badge size="sm" tone="warning">private allowed</Badge>}
                  </div>
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    onClick={() => setEdits({ ...edits, hosts: form.hosts.filter((item) => item.host !== host) })}
                  >
                    Remove
                  </Button>
                </li>
              ))}
            </ul>
          )}
        </div>

        <div className="space-y-1">
          <Label htmlFor="known-hosts">Target SSH known_hosts</Label>
          <Textarea
            id="known-hosts"
            rows={4}
            value={form.knownHosts}
            onChange={(event) => setEdits({ ...edits, knownHosts: event.target.value })}
            placeholder="prod.example.com ssh-ed25519 AAAAC3..."
            spellCheck={false}
            className="font-mono text-xs"
          />
        </div>

        <div className="space-y-2 rounded border border-dashed p-2.5">
          <label className="flex items-center gap-2 text-xs font-medium">
            <input
              type="checkbox"
              checked={form.dryRunSsh}
              onChange={(event) => setEdits({ ...edits, dryRunSsh: event.target.checked })}
            />
            Let dry runs of maintainers log in to the deploy hosts, to dry-activate
          </label>
          {form.dryRunSsh && (
            <div className="space-y-1">
              <Label htmlFor="dry-run-principals">Principals of dry runs (other than those of deployments)</Label>
              <Input
                id="dry-run-principals"
                value={form.dryRunPrincipals}
                onChange={(event) => setEdits({ ...edits, dryRunPrincipals: event.target.value })}
                placeholder="deploy-dryrun"
              />
            </div>
          )}
        </div>

        <Button type="submit" disabled={busy}>
          Save deploy settings
        </Button>
        {/* Here, where the button is: the top of the section can be out of sight. */}
        {error && <p role="alert" className="text-caption text-destructive">{error}</p>}
        {saved && <p role="status" className="text-caption text-success">Deploy settings saved.</p>}
      </form>
      <AlertDialog open={unreviewed !== null} onOpenChange={(open) => {
        if (!open) setUnreviewed(null);
      }}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>Deploy unreviewed commits?</AlertDialogTitle>
            <AlertDialogDescription>{unreviewed}</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>Cancel</AlertDialogCancel>
            <AlertDialogAction onClick={() => void save(true)}>Add anyway</AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </>
  );
}
