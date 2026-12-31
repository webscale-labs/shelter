"use client";

import * as React from "react";
import type { ProjectSecretKind, SecretAvailability } from "$/enums";
import {
  deleteProjectFetchHost,
  grantProjectInput,
  projectFetchHosts,
  projectInputGrants,
  revokeProjectInput,
  upsertProjectFetchHost,
} from "$/fetch_hosts";
import { type SecretAuditSummary, deleteProjectSecret, projectSecretAudit, projectSecrets, upsertProjectSecret } from "$/secrets";
import { setPinUpdatesManualOnly } from "$/settings";
import { useLoad, useTask } from "@/components/requests";
import { SettingsError, SettingsSection } from "@/components/settings-nav";
import { TextField } from "@/components/text-field";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { shortId, splitList } from "@/lib/format";

/** The choices of the form, and the shorter names in the badges of a stored secret. */
const KINDS: Record<ProjectSecretKind, { label: string; name: string }> = {
  http_header: { label: "HTTP header / token (stays on host)", name: "HTTP" },
  ssh_key: { label: "SSH key fallback (host SSH agent)", name: "SSH key" },
  file: { label: "File (enters the VM)", name: "file" },
};

const AVAILABILITIES: Record<SecretAvailability, { label: string; name: string }> = {
  trunk_effects: { label: "Trunk effects only", name: "trunk effects" },
  trunk_and_scheduled: { label: "Trunk & scheduled jobs", name: "trunk & scheduled effects" },
  source_fetch: { label: "Private flake input fetch (HTTP only)", name: "input fetches" },
};

/** The secret of an entry of the audit log, or the host of an app. */
function auditName({ name, host, port, action }: SecretAuditSummary): string {
  if (action.startsWith("data_")) return "Data of the app";
  if (name) return name;
  const address = host.includes(":") ? `[${host}]` : host;
  return port ? `${address}:${port}` : address;
}

/** What an entry of the audit log says of its secret or host. */
function auditText(entry: SecretAuditSummary): string {
  const app = entry.environment && (entry.environment === "preview" ? "previews" : entry.environment);
  const where = app ? ` for ${app}` : "";
  const who = entry.actor ? ` by ${entry.actor}` : "";
  const ofCommit = entry.commitId ? ` of ${shortId(entry.commitId)}` : "";
  switch (entry.action) {
    case "secret_set": return `set${where}${who}`;
    case "secret_replaced": return `replaced${where}${who}`;
    case "secret_deleted": return `removed${where}${who}`;
    case "preview_allowed": return `allowed for the preview of ${shortId(entry.commitId ?? "")}${who}`;
    case "preview_withdrawn": return `taken back from the preview of ${shortId(entry.commitId ?? "")}${who}`;
    case "host_allowed": return `allowed${where}${who}`;
    case "private_host_allowed": return `allowed with private addresses${where}${who}`;
    case "host_removed": return `removed${where}${who}`;
    case "data_backed_up": return `backed up${who}`;
    case "data_restored": return `replaced by a backup${ofCommit}${who}`;
    case "data_downloaded": return `downloaded from a backup${ofCommit}${who}`;
    case "data_deleted": return `deleted${who}`;
    case "data_resized": return `made larger${who}`;
    case "data_given_up": return `not stored to the end, as the app was ended${where}${who}`;
    case "app_start": return `given to the app of ${shortId(entry.commitId ?? "")}${where} (${entry.hitCount}×)`;
    case "app_use": return `used by the app of ${shortId(entry.commitId ?? "")}${where} → ${entry.host}:${entry.port} (${entry.hitCount}×)`;
    case "use_unknown": return "available to a lost run, use unknown";
    default: return `${entry.action} → ${entry.host}:${entry.port} (${entry.hitCount}×)`;
  }
}

const selectClass = "h-9 rounded-md border bg-background px-2.5 text-label";

export function SecretsSettingsSection({
  path,
  initialManualOnly,
}: {
  path: string;
  initialManualOnly: boolean;
}) {
  const secrets = useLoad(() => projectSecrets(path), [path]);
  const audit = useLoad(() => projectSecretAudit(path, 25), [path]);
  const hosts = useLoad(() => projectFetchHosts(path), [path]);
  const grants = useLoad(() => projectInputGrants(path), [path]);
  const [manualOnly, setManualOnly] = React.useState(initialManualOnly);
  const { busy: changing, error, run } = useTask();
  const saving = useTask();
  const busy = changing || saving.busy;

  const [newHost, setNewHost] = React.useState("");
  const [allowPrivate, setAllowPrivate] = React.useState(false);
  const [consumerPath, setConsumerPath] = React.useState("");

  const reloadSecrets = () => {
    secrets.reload();
    audit.reload();
  };

  const addHost = (event: React.FormEvent) => {
    event.preventDefault();
    const host = newHost.trim();
    if (!host) return;
    void run(async () => {
      await upsertProjectFetchHost(path, { host, allowPrivate });
      setNewHost("");
      setAllowPrivate(false);
      hosts.reload();
    });
  };

  const addGrant = (event: React.FormEvent) => {
    event.preventDefault();
    const consumer = consumerPath.trim();
    if (!consumer) return;
    void run(async () => {
      await grantProjectInput(path, consumer);
      setConsumerPath("");
      grants.reload();
    });
  };

  const removal = (label: string, remove: () => Promise<void>) => (
    <Button type="button" variant="secondary" size="sm" disabled={busy} onClick={() => void run(remove)}>{label}</Button>
  );

  return (
    <SettingsSection
      id="secrets"
      title="Secrets & Nix inputs"
      description="A saved secret can’t be shown again. HTTP tokens never enter a VM."
    >
      {error && <SettingsError>{error}</SettingsError>}
      {secrets.error && <SettingsError>The secrets could not be loaded: {secrets.error}</SettingsError>}
      {audit.error && <SettingsError>The audit log could not be loaded: {audit.error}</SettingsError>}
      {hosts.error && <SettingsError>The fetch hosts could not be loaded: {hosts.error}</SettingsError>}
      {grants.error && <SettingsError>The input grants could not be loaded: {grants.error}</SettingsError>}

      <div className="flex flex-col gap-3">
        <h3 className="text-label font-semibold">Project secrets</h3>
        {secrets.data === undefined ? (
          !secrets.error && <p className="text-caption text-muted-foreground">Loading the secrets…</p>
        ) : secrets.data.length === 0 ? (
          <p className="text-caption text-muted-foreground">No secrets stored for this project.</p>
        ) : (
          <ul className="divide-y rounded-md border">
            {secrets.data.map((secret) => (
              <li key={secret.id} className="flex flex-wrap items-center justify-between gap-2 px-3 py-2.5 text-caption">
                <div className="min-w-0 flex-1">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <span className="font-mono font-semibold text-foreground">{secret.name}</span>
                    <Badge size="sm" tone="neutral">{KINDS[secret.kind].name}</Badge>
                    <Badge size="sm" tone="outline">{AVAILABILITIES[secret.availability].name}</Badge>
                    {secret.entersVm && <Badge size="sm" tone="warning">enters the VM</Badge>}
                    {secret.hasDryRunValue && <Badge size="sm" tone="outline">dry-run set</Badge>}
                  </div>
                  <p className="mt-0.5 text-muted-foreground">
                    {secret.allowedHosts.length > 0 ? `Hosts: ${secret.allowedHosts.join(", ")} · ` : ""}v{secret.version}
                    {secret.lastUsedAt && (
                      <>
                        {" · Last used "}
                        <Time value={secret.lastUsedAt} />
                      </>
                    )}
                  </p>
                </div>
                {removal("Remove", async () => {
                  await deleteProjectSecret(path, secret.name);
                  reloadSecrets();
                })}
              </li>
            ))}
          </ul>
        )}

        <SecretForm path={path} busy={busy} error={saving.error} run={saving.run} onSaved={reloadSecrets} />

        {audit.data && audit.data.length > 0 && (
          <div className="grid gap-1.5">
            <h4 className="text-caption font-semibold text-muted-foreground">Audit log</h4>
            <ul className="divide-y rounded-md border text-caption">
              {audit.data.map((use) => (
                <li key={use.id} className="flex flex-wrap items-center justify-between gap-2 px-3 py-1.5">
                  <span>
                    <span className="font-mono font-semibold break-all">{auditName(use)}</span>{" "}
                    <span className="text-muted-foreground">{auditText(use)}</span>
                  </span>
                  <Time value={use.createdAt} className="text-muted-foreground" />
                </li>
              ))}
            </ul>
          </div>
        )}
      </div>

      <div className="flex flex-col gap-2.5 border-t pt-4">
        <h3 className="text-label font-semibold">Extra source fetch hosts</h3>
        {hosts.data && hosts.data.length > 0 && (
          <ul className="divide-y rounded-md border text-caption">
            {hosts.data.map((host) => (
              <li key={host.host} className="flex items-center justify-between gap-2 px-3 py-2">
                <span className="flex items-center gap-2 font-mono">
                  {host.host}
                  {host.allowPrivate && <Badge size="sm" tone="warning">private IP approved</Badge>}
                </span>
                {removal("Remove", async () => {
                  await deleteProjectFetchHost(path, host.host);
                  hosts.reload();
                })}
              </li>
            ))}
          </ul>
        )}
        <form className="flex flex-wrap items-center gap-2" onSubmit={addHost}>
          <Input aria-label="Fetch host" className="max-w-xs" value={newHost} onChange={(event) => setNewHost(event.target.value)} placeholder="git.example.org or git.internal:8443" />
          <label className="flex items-center gap-1.5 text-caption">
            <input type="checkbox" checked={allowPrivate} onChange={(event) => setAllowPrivate(event.target.checked)} />
            Allow private IPs (admin)
          </label>
          <Button type="submit" variant="secondary" disabled={busy}>Add host</Button>
        </form>
      </div>

      <div className="flex flex-col gap-2.5 border-t pt-4">
        <h3 className="text-label font-semibold">Private-project input grants</h3>
        <p className="text-caption text-muted-foreground">
          <strong>Everyone who can read the other project</strong> can download its trunk builds, which can contain the
          source of this one.
        </p>
        {grants.data && grants.data.length > 0 && (
          <ul className="divide-y rounded-md border text-caption">
            {grants.data.map((grant) => (
              <li key={grant.consumerProjectId} className="flex items-center justify-between gap-2 px-3 py-2">
                <span className="font-mono">{grant.consumerPath ?? "A project that you can't read"}</span>
                {removal("Revoke", async () => {
                  await revokeProjectInput(path, grant.consumerProjectId);
                  grants.reload();
                })}
              </li>
            ))}
          </ul>
        )}
        <form className="flex flex-wrap items-center gap-2" onSubmit={addGrant}>
          <Input aria-label="Project to grant access to" className="max-w-xs" value={consumerPath} onChange={(event) => setConsumerPath(event.target.value)} placeholder="owner/consumer-repo" />
          <Button type="submit" variant="secondary" disabled={busy}>Grant access</Button>
        </form>
      </div>

      <div className="flex flex-col gap-2 border-t pt-4">
        <h3 className="text-label font-semibold">Pinned dependency updates</h3>
        <label className="flex items-center gap-2 text-caption">
          <input
            type="checkbox"
            checked={manualOnly}
            disabled={busy}
            onChange={(event) => {
              const next = event.target.checked;
              void run(async () => setManualOnly(await setPinUpdatesManualOnly(path, next)));
            }}
          />
          <span>Pin updates: manual only</span>
        </label>
      </div>
    </SettingsSection>
  );
}

/** Adds a secret, or replaces the one of the same name. */
function SecretForm({ path, busy, error, run, onSaved }: {
  path: string;
  /** Whether anything in the section runs. */
  busy: boolean;
  error: string | null;
  run: (save: () => Promise<void>) => Promise<void>;
  onSaved: () => void;
}) {
  const [name, setName] = React.useState("");
  const [kind, setKind] = React.useState<ProjectSecretKind>("http_header");
  const [headerName, setHeaderName] = React.useState("");
  const [allowedHosts, setAllowedHosts] = React.useState("");
  const [availability, setAvailability] = React.useState<SecretAvailability>("trunk_effects");
  const [value, setValue] = React.useState("");
  const [dryRunValue, setDryRunValue] = React.useState("");

  const save = (event: React.FormEvent) => {
    event.preventDefault();
    void run(async () => {
      await upsertProjectSecret(path, {
        name: name.trim(),
        kind,
        headerName: headerName.trim() || null,
        allowedHosts: kind === "file" ? [] : splitList(allowedHosts),
        availability,
        value,
        dryRunValue: kind === "ssh_key" ? null : dryRunValue || null,
      });
      setName("");
      setHeaderName("");
      setAllowedHosts("");
      setValue("");
      setDryRunValue("");
      onSaved();
    });
  };

  return (
    <form className="grid gap-2.5 rounded-md border p-3" onSubmit={save}>
      <p className="text-caption font-semibold">Add or replace secret</p>
      <div className="grid gap-2 sm:grid-cols-2">
        <TextField id="secret-name" label="Name" value={name} onChange={setName} placeholder="GITHUB_TOKEN" required />
        <div className="grid gap-1">
          <Label htmlFor="secret-kind">Kind</Label>
          <select id="secret-kind" className={selectClass} value={kind} onChange={(event) => setKind(event.target.value as ProjectSecretKind)}>
            {Object.entries(KINDS).map(([value, { label }]) => <option key={value} value={value}>{label}</option>)}
          </select>
        </div>
      </div>
      <div className="grid gap-2 sm:grid-cols-2">
        <div className="grid gap-1">
          <Label htmlFor="secret-avail">Availability</Label>
          <select id="secret-avail" className={selectClass} value={availability} onChange={(event) => setAvailability(event.target.value as SecretAvailability)}>
            {Object.entries(AVAILABILITIES).map(([value, { label }]) => <option key={value} value={value}>{label}</option>)}
          </select>
        </div>
        {kind !== "file" && (
          <TextField
            id="secret-hosts"
            label="Allowed hosts (comma-separated)"
            value={allowedHosts}
            onChange={setAllowedHosts}
            placeholder={kind === "ssh_key" ? "web1.example.com" : "github.com:443, api.github.com:443"}
          />
        )}
      </div>
      {availability === "source_fetch" && (
        <p className="text-caption text-muted-foreground">
          <strong>Everyone who can read this project</strong> can download its trunk builds, which can contain the
          source of these inputs.
        </p>
      )}
      {kind === "http_header" ? (
        <>
          <TextField id="secret-header"
            label={`HTTP header name (optional; ${availability === "source_fetch" ? "defaults to authorization" : "without one, any header"})`}
            value={headerName} onChange={setHeaderName}
            placeholder={availability === "source_fetch" ? "authorization" : undefined} />
          <div className="grid gap-2 sm:grid-cols-2">
            <TextField id="secret-value" label="Secret value (write-only)" type="password" autoComplete="off" value={value} onChange={setValue} required />
            <TextField id="secret-dry-run" label="Dry-run value for scratch runs (optional)" autoComplete="off"
              value={dryRunValue} onChange={setDryRunValue} placeholder="Without one, dry runs only record its requests" />
          </div>
        </>
      ) : (
        // A one-line field drops the line breaks of keys and files.
        <>
          <div className="grid gap-1">
            <Label htmlFor="secret-value">
              {kind === "ssh_key" ? "Private key, without a passphrase (write-only)" : "Contents of the file (write-only)"}
            </Label>
            <Textarea
              id="secret-value"
              rows={5}
              autoComplete="off"
              spellCheck={false}
              className="font-mono text-xs"
              value={value}
              onChange={(event) => setValue(event.target.value)}
              placeholder={kind === "ssh_key" ? "-----BEGIN OPENSSH PRIVATE KEY-----" : undefined}
              required
            />
          </div>
          {kind === "file" && (
            <div className="grid gap-1">
              <Label htmlFor="secret-dry-run">Contents for dry runs (optional)</Label>
              <Textarea
                id="secret-dry-run"
                rows={3}
                autoComplete="off"
                spellCheck={false}
                className="font-mono text-xs"
                value={dryRunValue}
                onChange={(event) => setDryRunValue(event.target.value)}
              />
            </div>
          )}
        </>
      )}
      <div>
        <Button type="submit" disabled={busy}>Save secret</Button>
        {error && <p role="alert" className="mt-2 text-caption text-destructive">{error}</p>}
      </div>
    </form>
  );
}
