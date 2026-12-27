"use client";

import * as React from "react";
import type { ProjectSecretKind, SecretAvailability } from "$/enums";
import {
  type ProjectFetchHostSummary,
  type ProjectInputGrantSummary,
  deleteProjectFetchHost,
  grantProjectInput,
  projectFetchHosts,
  projectInputGrants,
  revokeProjectInput,
  upsertProjectFetchHost,
} from "$/fetch_hosts";
import {
  type ProjectSecretSummary,
  type SecretAuditSummary,
  deleteProjectSecret,
  projectSecretAudit,
  projectSecrets,
  upsertProjectSecret,
} from "$/secrets";
import { setPinUpdatesManualOnly } from "$/settings";
import { errorMessage } from "@/components/problem";
import { SettingsSection } from "@/components/settings-nav";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";

const SECRET_KINDS: { value: ProjectSecretKind; label: string }[] = [
  { value: "http_header", label: "HTTP header / token (stays on host)" },
  { value: "ssh_key", label: "SSH key fallback (host SSH agent)" },
  { value: "file", label: "File (enters the VM)" },
];

const AVAILABILITY_OPTIONS: { value: SecretAvailability; label: string }[] = [
  { value: "trunk_effects", label: "Trunk effects only" },
  { value: "trunk_and_scheduled", label: "Trunk & scheduled jobs" },
  { value: "source_fetch", label: "Private flake input fetch (HTTP only)" },
];

/** Shorter, for the badges of a stored secret. */
const KIND_NAMES: Record<ProjectSecretKind, string> = { http_header: "HTTP", ssh_key: "SSH key", file: "file" };
const AVAILABILITY_NAMES: Record<SecretAvailability, string> = {
  trunk_effects: "trunk effects",
  trunk_and_scheduled: "trunk & scheduled effects",
  source_fetch: "input fetches",
};

export function SecretsSettingsSection({
  path,
  initialManualOnly,
}: {
  path: string;
  initialManualOnly: boolean;
}) {
  const [secrets, setSecrets] = React.useState<ProjectSecretSummary[] | null>(null);
  const [audit, setAudit] = React.useState<SecretAuditSummary[]>([]);
  const [hosts, setHosts] = React.useState<ProjectFetchHostSummary[]>([]);
  const [grants, setGrants] = React.useState<ProjectInputGrantSummary[]>([]);
  const [manualOnly, setManualOnly] = React.useState(initialManualOnly);
  const [error, setError] = React.useState<string | null>(null);
  /** Loads that failed, by what they load. */
  const [loadErrors, setLoadErrors] = React.useState<Record<string, string>>({});
  const [busy, setBusy] = React.useState(false);

  // Secret form state (write-only)
  const [secretError, setSecretError] = React.useState<string | null>(null);
  const [name, setName] = React.useState("");
  const [kind, setKind] = React.useState<ProjectSecretKind>("http_header");
  const [headerName, setHeaderName] = React.useState("");
  const [allowedHosts, setAllowedHosts] = React.useState("");
  const [availability, setAvailability] = React.useState<SecretAvailability>("trunk_effects");
  const [secretValue, setSecretValue] = React.useState("");
  const [dryRunValue, setDryRunValue] = React.useState("");

  // Fetch host & input grant form state
  const [newHost, setNewHost] = React.useState("");
  const [allowPrivate, setAllowPrivate] = React.useState(false);
  const [consumerPath, setConsumerPath] = React.useState("");

  const reload = React.useCallback(() => {
    const load = <T,>(what: string, request: Promise<T>, apply: (value: T) => void) => {
      request.then(apply, (err: unknown) =>
        setLoadErrors((errors) => ({ ...errors, [what]: errorMessage(err) })),
      );
    };
    setLoadErrors({});
    load("The secrets", projectSecrets(path), setSecrets);
    load("The uses of secrets", projectSecretAudit(path, 25), setAudit);
    load("The fetch hosts", projectFetchHosts(path), setHosts);
    load("The input grants", projectInputGrants(path), setGrants);
  }, [path]);

  React.useEffect(() => {
    reload();
  }, [reload]);

  const handleSaveSecret = async (event: React.FormEvent) => {
    event.preventDefault();
    setBusy(true);
    setSecretError(null);
    try {
      const parsedHosts = allowedHosts
        .split(/[,\s]+/)
        .map((s) => s.trim())
        .filter(Boolean);
      await upsertProjectSecret(path, {
        name: name.trim(),
        kind,
        headerName: headerName.trim() || null,
        allowedHosts: parsedHosts,
        availability,
        value: secretValue,
        dryRunValue: kind === "ssh_key" ? null : dryRunValue || null,
      });
      setName("");
      setHeaderName("");
      setAllowedHosts("");
      setSecretValue("");
      setDryRunValue("");
      reload();
    } catch (err: unknown) {
      setSecretError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const handleDeleteSecret = async (secretName: string) => {
    setBusy(true);
    setError(null);
    try {
      await deleteProjectSecret(path, secretName);
      reload();
    } catch (err: unknown) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const handleAddHost = async (event: React.FormEvent) => {
    event.preventDefault();
    if (!newHost.trim()) return;
    setBusy(true);
    setError(null);
    try {
      await upsertProjectFetchHost(path, {
        host: newHost.trim(),
        allowPrivate,
      });
      setNewHost("");
      setAllowPrivate(false);
      reload();
    } catch (err: unknown) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const handleDeleteHost = async (host: string) => {
    setBusy(true);
    setError(null);
    try {
      await deleteProjectFetchHost(path, host);
      reload();
    } catch (err: unknown) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const handleAddGrant = async (event: React.FormEvent) => {
    event.preventDefault();
    if (!consumerPath.trim()) return;
    setBusy(true);
    setError(null);
    try {
      await grantProjectInput(path, consumerPath.trim());
      setConsumerPath("");
      reload();
    } catch (err: unknown) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const handleRevokeGrant = async (consumer: string) => {
    setBusy(true);
    setError(null);
    try {
      await revokeProjectInput(path, consumer);
      reload();
    } catch (err: unknown) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const handleToggleManualPins = async (next: boolean) => {
    setBusy(true);
    setError(null);
    try {
      const saved = await setPinUpdatesManualOnly(path, next);
      setManualOnly(saved);
    } catch (err: unknown) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <SettingsSection
      id="secrets"
      title="Secrets & Nix inputs"
      description={
        <p className="text-caption text-muted-foreground">
          Write-only secrets encrypted at rest (HTTP tokens stay on the host proxy and never enter VMs), extra fetch
          hosts for self-hosted Git servers, private-project input grants, and pinned dependency updates.
        </p>
      }
    >
      {error && (
        <p role="alert" className="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-caption text-destructive">
          {error}
        </p>
      )}

      {Object.entries(loadErrors).map(([what, reason]) => (
        <p key={what} role="alert" className="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-caption text-destructive">
          {what} could not be loaded: {reason}
        </p>
      ))}

      <div className="flex flex-col gap-3">
        <h3 className="text-label font-semibold">Project secrets</h3>
        {secrets === null ? (
          !loadErrors["The secrets"] && <p className="text-caption text-muted-foreground">Loading the secrets…</p>
        ) : secrets.length === 0 ? (
          <p className="text-caption text-muted-foreground">No secrets stored for this project.</p>
        ) : (
          <ul className="divide-y rounded-md border">
            {secrets.map((sec) => (
              <li key={sec.id} className="flex flex-wrap items-center justify-between gap-2 px-3 py-2.5 text-caption">
                <div className="min-w-0 flex-1">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <span className="font-mono font-semibold text-foreground">{sec.name}</span>
                    <Badge size="sm" tone="neutral">{KIND_NAMES[sec.kind]}</Badge>
                    <Badge size="sm" tone="outline">{AVAILABILITY_NAMES[sec.availability]}</Badge>
                    {sec.entersVm && <Badge size="sm" tone="warning">enters the VM</Badge>}
                    {sec.hasDryRunValue && <Badge size="sm" tone="outline">dry-run set</Badge>}
                  </div>
                  <p className="mt-0.5 text-muted-foreground">
                    {sec.allowedHosts.length > 0 ? `Hosts: ${sec.allowedHosts.join(", ")} · ` : ""}v{sec.version}
                    {sec.lastUsedAt && (
                      <>
                        {" · Last used "}
                        <Time value={sec.lastUsedAt} />
                      </>
                    )}
                  </p>
                </div>
                <Button type="button" variant="secondary" size="sm" disabled={busy} onClick={() => void handleDeleteSecret(sec.name)}>
                  Remove
                </Button>
              </li>
            ))}
          </ul>
        )}

        <form className="grid gap-2.5 rounded-md border p-3" onSubmit={(e) => void handleSaveSecret(e)}>
          <p className="text-caption font-semibold">Add or replace secret</p>
          <div className="grid gap-2 sm:grid-cols-2">
            <div className="grid gap-1">
              <Label htmlFor="secret-name">Name</Label>
              <Input id="secret-name" value={name} onChange={(e) => setName(e.target.value)} placeholder="GITHUB_TOKEN" required />
            </div>
            <div className="grid gap-1">
              <Label htmlFor="secret-kind">Kind</Label>
              <select
                id="secret-kind"
                className="h-9 rounded-md border bg-background px-2.5 text-label"
                value={kind}
                onChange={(e) => setKind(e.target.value as ProjectSecretKind)}
              >
                {SECRET_KINDS.map((opt) => (
                  <option key={opt.value} value={opt.value}>{opt.label}</option>
                ))}
              </select>
            </div>
          </div>
          <div className="grid gap-2 sm:grid-cols-2">
            <div className="grid gap-1">
              <Label htmlFor="secret-avail">Availability</Label>
              <select
                id="secret-avail"
                className="h-9 rounded-md border bg-background px-2.5 text-label"
                value={availability}
                onChange={(e) => setAvailability(e.target.value as SecretAvailability)}
              >
                {AVAILABILITY_OPTIONS.map((opt) => (
                  <option key={opt.value} value={opt.value}>{opt.label}</option>
                ))}
              </select>
            </div>
            <div className="grid gap-1">
              <Label htmlFor="secret-hosts">Allowed hosts (comma-separated)</Label>
              <Input
                id="secret-hosts"
                value={allowedHosts}
                onChange={(e) => setAllowedHosts(e.target.value)}
                placeholder="github.com:443, api.github.com:443"
              />
            </div>
          </div>
          {availability === "source_fetch" && (
            <p className="text-caption text-muted-foreground">
              Only people with a role in this project see the logs of builds that use such an input. But trunk builds go
              into the project&apos;s binary cache, where <strong>everyone who can read this project</strong> can download
              them, and a build can contain the source of its inputs.
            </p>
          )}
          {kind === "http_header" && (
            <div className="grid gap-1">
              <Label htmlFor="secret-header">HTTP header name (optional; defaults to authorization)</Label>
              <Input id="secret-header" value={headerName} onChange={(e) => setHeaderName(e.target.value)} placeholder="authorization" />
            </div>
          )}
          {kind === "http_header" ? (
            <div className="grid gap-2 sm:grid-cols-2">
              <div className="grid gap-1">
                <Label htmlFor="secret-value">Secret value (write-only)</Label>
                <Input id="secret-value" type="password" autoComplete="off" value={secretValue} onChange={(e) => setSecretValue(e.target.value)} required />
              </div>
              <div className="grid gap-1">
                <Label htmlFor="secret-dry-run">Dry-run value for scratch runs (optional)</Label>
                <Input id="secret-dry-run" autoComplete="off" value={dryRunValue} onChange={(e) => setDryRunValue(e.target.value)} placeholder="Without one, dry runs only record its requests" />
              </div>
            </div>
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
                  value={secretValue}
                  onChange={(e) => setSecretValue(e.target.value)}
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
                    onChange={(e) => setDryRunValue(e.target.value)}
                  />
                </div>
              )}
            </>
          )}
          <div>
            <Button type="submit" disabled={busy}>Save secret</Button>
            {secretError && <p role="alert" className="mt-2 text-caption text-destructive">{secretError}</p>}
          </div>
        </form>

        {audit.length > 0 && (
          <div className="grid gap-1.5">
            <h4 className="text-caption font-semibold text-muted-foreground">Recent secret uses</h4>
            <ul className="divide-y rounded-md border text-caption">
              {audit.map((ev) => (
                <li key={ev.id} className="flex flex-wrap items-center justify-between gap-2 px-3 py-1.5">
                  <span>
                    <span className="font-mono font-semibold">{ev.name}</span>{" "}
                    <span className="text-muted-foreground">
                      {ev.action} → {ev.host}:{ev.port} ({ev.hitCount}×)
                    </span>
                  </span>
                  <Time value={ev.createdAt} className="text-muted-foreground" />
                </li>
              ))}
            </ul>
          </div>
        )}
      </div>

      <div className="flex flex-col gap-2.5 border-t pt-4">
        <h3 className="text-label font-semibold">Extra source fetch hosts</h3>
        <p className="text-caption text-muted-foreground">
          Allow self-hosted Git, GitLab, SourceHut, or tarball servers in this project&apos;s Nix fetch VMs. Enabling private
          IP access requires an instance admin.
        </p>
        {hosts.length > 0 && (
          <ul className="divide-y rounded-md border text-caption">
            {hosts.map((h) => (
              <li key={h.host} className="flex items-center justify-between gap-2 px-3 py-2">
                <span className="flex items-center gap-2 font-mono">
                  {h.host}
                  {h.allowPrivate && <Badge size="sm" tone="warning">private IP approved</Badge>}
                </span>
                <Button type="button" variant="secondary" size="sm" disabled={busy} onClick={() => void handleDeleteHost(h.host)}>
                  Remove
                </Button>
              </li>
            ))}
          </ul>
        )}
        <form className="flex flex-wrap items-center gap-2" onSubmit={(e) => void handleAddHost(e)}>
          <Input aria-label="Fetch host" className="max-w-xs" value={newHost} onChange={(e) => setNewHost(e.target.value)} placeholder="git.example.org or git.internal:8443" />
          <label className="flex items-center gap-1.5 text-caption">
            <input type="checkbox" checked={allowPrivate} onChange={(e) => setAllowPrivate(e.target.checked)} />
            Allow private IPs (admin)
          </label>
          <Button type="submit" variant="secondary" disabled={busy}>Add host</Button>
        </form>
      </div>

      <div className="flex flex-col gap-2.5 border-t pt-4">
        <h3 className="text-label font-semibold">Private-project input grants</h3>
        <p className="text-caption text-muted-foreground">
          Allow another project on this server to export commits of this private project as pinned Nix flake inputs. Its
          trunk builds go into its binary cache, where <strong>everyone who can read that project</strong> can download
          them, and a build can contain the source of its inputs.
        </p>
        {grants.length > 0 && (
          <ul className="divide-y rounded-md border text-caption">
            {grants.map((g) => (
              <li key={g.consumerProjectId} className="flex items-center justify-between gap-2 px-3 py-2">
                <span className="font-mono">{g.consumerPath ?? "A project that you can't read"}</span>
                <Button type="button" variant="secondary" size="sm" disabled={busy} onClick={() => void handleRevokeGrant(g.consumerProjectId)}>
                  Revoke
                </Button>
              </li>
            ))}
          </ul>
        )}
        <form className="flex flex-wrap items-center gap-2" onSubmit={(e) => void handleAddGrant(e)}>
          <Input aria-label="Project to grant access to" className="max-w-xs" value={consumerPath} onChange={(e) => setConsumerPath(e.target.value)} placeholder="owner/consumer-repo" />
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
            onChange={(e) => void handleToggleManualPins(e.target.checked)}
          />
          <span>
            <strong>Pin updates: manual only</strong> — show an <em>Update pin</em> button instead of committing automatic
            lock bumps when a pinned dependency merges.
          </span>
        </label>
      </div>
    </SettingsSection>
  );
}
