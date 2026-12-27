"use client";

import * as React from "react";

import {
  type CiRunnerSummary,
  type CreatedCiRunner,
  type RunnerListResponse,
  type RunnerStop,
  createInstanceCiRunner,
  createProjectCiRunner,
  deleteInstanceCiRunner,
  deleteProjectCiRunner,
  instanceCiRunners,
  projectCiRunners,
  setInstanceCiRunnerEffectsTrust,
  setProjectCiLabels,
  takeOverInstanceCiRunner,
  takeOverProjectCiRunner,
  toggleInstanceCiRunner,
  toggleProjectCiRunner,
} from "$/ci_runners";
import { errorMessage } from "@/components/problem";
import { SettingsSection } from "@/components/settings-nav";
import { Time } from "@/components/time";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Snippet } from "@/components/ui/snippet";
import { nixString, shellWord } from "@/lib/commands";

const COMMON_SYSTEMS = ["x86_64-linux", "aarch64-linux", "aarch64-darwin"] as const;

type Props =
  | { scope: "instance"; path?: undefined }
  | { scope: "project"; path: string };

/** Why a runner gets no work until someone takes it over. */
function stopReason(stopped: RunnerStop, owner: string | null): string {
  const who = owner === null ? "Whoever registered it" : `@${owner}`;
  switch (stopped) {
    case "banned":
      return `${who} is banned from this server.`;
    case "not_admin":
      return `${who} is no longer a server admin.`;
    case "not_maintainer":
      return `${who} no longer maintains this project.`;
    case "account_gone":
      return `${who} has no account here any more.`;
  }
}

function buildCliSnippet(origin: string, runner: CiRunnerSummary): string {
  const lines = [
    "shelter-runner \\",
    `  --server ${shellWord(origin)} \\`,
    "  --token-file /run/credentials/shelter-runner/token \\",
    "  --vmm /path/to/playpen-vmm \\",
    "  --image /path/to/playpen-nix-image \\",
    "  --state-dir /var/lib/shelter-runner \\",
    `  --concurrency ${runner.concurrency}`,
  ];
  for (const label of runner.labels) {
    lines[lines.length - 1] += " \\";
    lines.push(`  --label ${shellWord(label)}`);
  }
  return lines.join("\n");
}

function buildNixosSnippet(origin: string, runner: CiRunnerSummary): string {
  const lines = [
    "# `inputs.shelter` is the flake of this Shelter server's version.",
    "imports = [ inputs.shelter.nixosModules.shelter-runner ];",
    "services.shelter-runner = {",
    "  enable = true;",
    `  serverUrl = ${nixString(origin)};`,
    "  # A file outside the Nix store, which every user can read.",
    '  tokenFile = "/run/secrets/shelter-runner-token";',
    `  concurrency = ${runner.concurrency};`,
  ];
  if (runner.labels.length > 0) {
    lines.push(`  labels = [ ${runner.labels.map(nixString).join(" ")} ];`);
  }
  return [...lines, "};"].join("\n");
}

/** The labels that a runner needs for the jobs of a project. */
function RequiredLabels({ path, labels, onSaved }: { path: string; labels: string[]; onSaved: () => void }) {
  const [text, setText] = React.useState(labels.join(", "));
  const [saving, setSaving] = React.useState(false);
  const [error, setError] = React.useState<string | null>(null);
  const save = (event: React.FormEvent) => {
    event.preventDefault();
    setSaving(true);
    setError(null);
    setProjectCiLabels(path, text.split(",")).then(
      (stored) => {
        setText(stored.join(", "));
        setSaving(false);
        onSaved();
      },
      (err: unknown) => {
        setError(errorMessage(err));
        setSaving(false);
      },
    );
  };
  return (
    <form onSubmit={save} className="flex flex-col gap-1">
      <label className="flex flex-col gap-1">
        <span className="text-caption font-medium text-foreground">
          Labels this project&apos;s jobs need{" "}
          <span className="font-normal text-muted-foreground">(comma-separated)</span>
        </span>
        <input
          type="text"
          value={text}
          onChange={(e) => setText(e.target.value)}
          placeholder="none"
          className="rounded-md border bg-background px-2.5 py-1.5 font-mono text-caption"
        />
      </label>
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="text-caption text-muted-foreground">
          The server&apos;s own runner has no labels.
        </span>
        <Button type="submit" size="sm" variant="secondary" disabled={saving}>
          {saving ? "Saving…" : "Save labels"}
        </Button>
      </div>
      {error && (
        <p role="alert" className="text-caption text-destructive">
          {error}
        </p>
      )}
    </form>
  );
}

/**
 * Manages remote `shelter-runner` CI agents for either the entire Shelter instance (admins)
 * or a single project (maintainers).
 */
export function CiRunnersSection(props: Props) {
  const { scope } = props;
  const projectPath = scope === "project" ? props.path : null;

  const [data, setData] = React.useState<RunnerListResponse | null>(null);
  const [loading, setLoading] = React.useState(true);
  const [error, setError] = React.useState<string | null>(null);

  const [showCreate, setShowCreate] = React.useState(false);
  const [name, setName] = React.useState("");
  const [selectedSystems, setSelectedSystems] = React.useState<string[]>(["x86_64-linux"]);
  const [labelsInput, setLabelsInput] = React.useState("");
  const [concurrency, setConcurrency] = React.useState("1");
  const [submitting, setSubmitting] = React.useState(false);

  const [created, setCreated] = React.useState<CreatedCiRunner | null>(null);
  const [takenOver, setTakenOver] = React.useState(false);
  const [copiedToken, setCopiedToken] = React.useState(false);
  const [snippetTab, setSnippetTab] = React.useState<"cli" | "nixos">("cli");
  const [busyId, setBusyId] = React.useState<string | null>(null);

  const reload = React.useCallback(() => {
    const req =
      scope === "instance"
        ? instanceCiRunners()
        : projectCiRunners(projectPath ?? "");
    req.then(
      (res) => {
        setData(res);
        setLoading(false);
      },
      (err: unknown) => {
        setError(errorMessage(err));
        setLoading(false);
      },
    );
  }, [scope, projectPath]);

  React.useEffect(() => {
    reload();
  }, [reload]);

  const toggleSystem = (sys: string) => {
    setSelectedSystems((prev) =>
      prev.includes(sys) ? prev.filter((item) => item !== sys) : [...prev, sys],
    );
  };

  const handleCreate = (event: React.FormEvent) => {
    event.preventDefault();
    if (!name.trim()) {
      setError("Enter a name for this runner.");
      return;
    }
    const systems = selectedSystems.length > 0 ? selectedSystems : ["x86_64-linux"];
    const labels = labelsInput
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
    const parsedConcurrency = Math.max(1, Math.min(64, Number.parseInt(concurrency, 10) || 1));

    setSubmitting(true);
    setError(null);
    const req =
      scope === "instance"
        ? createInstanceCiRunner(name.trim(), systems, labels, parsedConcurrency)
        : createProjectCiRunner(projectPath ?? "", name.trim(), systems, labels, parsedConcurrency);

    req.then(
      (res) => {
        setCreated(res);
        setTakenOver(false);
        setCopiedToken(false);
        setShowCreate(false);
        setName("");
        setLabelsInput("");
        setConcurrency("1");
        setSubmitting(false);
        reload();
      },
      (err: unknown) => {
        setError(errorMessage(err));
        setSubmitting(false);
      },
    );
  };

  const handleToggle = (runner: CiRunnerSummary) => {
    setBusyId(runner.id);
    setError(null);
    const req =
      scope === "instance"
        ? toggleInstanceCiRunner(runner.id, !runner.enabled)
        : toggleProjectCiRunner(projectPath ?? "", runner.id, !runner.enabled);
    req.then(
      () => {
        setBusyId(null);
        reload();
      },
      (err: unknown) => {
        setError(errorMessage(err));
        setBusyId(null);
      },
    );
  };

  const handleTakeOver = (runner: CiRunnerSummary) => {
    setBusyId(runner.id);
    setError(null);
    const req =
      scope === "instance"
        ? takeOverInstanceCiRunner(runner.id)
        : takeOverProjectCiRunner(projectPath ?? "", runner.id);
    req.then(
      (res) => {
        setCreated(res);
        setTakenOver(true);
        setCopiedToken(false);
        setBusyId(null);
        reload();
      },
      (err: unknown) => {
        setError(errorMessage(err));
        setBusyId(null);
      },
    );
  };

  const handleTrust = (runner: CiRunnerSummary) => {
    setBusyId(runner.id);
    setError(null);
    setInstanceCiRunnerEffectsTrust(runner.id, !runner.trustedForEffects).then(
      () => {
        setBusyId(null);
        reload();
      },
      (err: unknown) => {
        setError(errorMessage(err));
        setBusyId(null);
      },
    );
  };

  const handleDelete = (runner: CiRunnerSummary) => {
    setBusyId(runner.id);
    setError(null);
    const req =
      scope === "instance"
        ? deleteInstanceCiRunner(runner.id)
        : deleteProjectCiRunner(projectPath ?? "", runner.id);
    req.then(
      () => {
        setBusyId(null);
        if (created?.runner.id === runner.id) setCreated(null);
        reload();
      },
      (err: unknown) => {
        setError(errorMessage(err));
        setBusyId(null);
      },
    );
  };

  const handleCopyToken = () => {
    if (!created) return;
    navigator.clipboard?.writeText(created.token).then(
      () => setCopiedToken(true),
      () => {},
    );
  };

  const origin = data?.origin ?? "https://shelter.example";

  return (
    <SettingsSection
      id="ci-runners"
      title={scope === "instance" ? "Instance CI runners" : "CI runners"}
      description={
        <p className="text-caption text-muted-foreground">
          {scope === "instance"
            ? "These take jobs of all projects."
            : "These take jobs of this project only. A runner stops when whoever registered it no longer maintains the project."}
        </p>
      }
      action={
        <Button size="sm" onClick={() => setShowCreate((open) => !open)}>
          {showCreate ? "Cancel" : "Add runner"}
        </Button>
      }
    >
      {error && (
        <p role="alert" className="text-caption text-destructive">
          {error}
        </p>
      )}

      {data?.localRunnerEnabled && (
        <div className="flex flex-wrap items-center gap-2 rounded-md border bg-secondary/40 px-3 py-2 text-caption">
          <Badge size="sm" tone="success">
            <BadgeDot />
            This server
          </Badge>
          <code className="font-mono text-muted-foreground">x86_64-linux</code>
        </div>
      )}

      {created && (
        <div className="flex flex-col gap-2.5 rounded-md border border-primary/40 bg-secondary/40 p-3.5">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <Badge size="sm" tone="success">{takenOver ? "Runner taken over" : "Runner registered"}</Badge>
              <span className="text-label font-semibold">{created.runner.name}</span>
            </div>
            <Button size="sm" variant="ghost" onClick={() => setCreated(null)}>
              Dismiss
            </Button>
          </div>
          <p className="text-caption text-muted-foreground">
            Save this token now. It is not shown again.
            {takenOver && " Give it to the runner and restart that: the old one no longer works."}
          </p>
          <div className="flex flex-wrap items-center gap-2">
            <code className="min-w-0 flex-1 break-all rounded border bg-background px-2.5 py-1.5 font-mono text-caption">
              {created.token}
            </code>
            <Button size="sm" variant="secondary" onClick={handleCopyToken}>
              {copiedToken ? "Copied" : "Copy token"}
            </Button>
          </div>
          <div className="flex items-center gap-1.5 pt-1">
            <Button
              size="sm"
              variant={snippetTab === "cli" ? "secondary" : "ghost"}
              onClick={() => setSnippetTab("cli")}
            >
              CLI command
            </Button>
            <Button
              size="sm"
              variant={snippetTab === "nixos" ? "secondary" : "ghost"}
              onClick={() => setSnippetTab("nixos")}
            >
              NixOS module
            </Button>
          </div>
          <Snippet
            lines={(snippetTab === "cli"
              ? buildCliSnippet(origin, created.runner)
              : buildNixosSnippet(origin, created.runner)
            ).split("\n")}
          />
        </div>
      )}

      {projectPath !== null && data && (
        <RequiredLabels path={projectPath} labels={data.requiredLabels} onSaved={reload} />
      )}

      {showCreate && (
        <form onSubmit={handleCreate} className="flex flex-col gap-3 rounded-md border bg-secondary/20 p-3.5">
          <div className="grid gap-3 sm:grid-cols-2">
            <label className="flex flex-col gap-1">
              <span className="text-caption font-medium text-foreground">Runner name</span>
              <input
                type="text"
                value={name}
                onChange={(e) => setName(e.target.value)}
                placeholder="hetzner-arm-1"
                className="rounded-md border bg-background px-2.5 py-1.5 text-label"
                required
              />
            </label>
            <label className="flex flex-col gap-1">
              <span className="text-caption font-medium text-foreground">Max concurrent jobs</span>
              <input
                type="number"
                min={1}
                max={64}
                value={concurrency}
                onChange={(e) => setConcurrency(e.target.value)}
                className="rounded-md border bg-background px-2.5 py-1.5 text-label"
              />
            </label>
          </div>

          <fieldset className="flex flex-col gap-1.5">
            <legend className="text-caption font-medium text-foreground">Nix systems</legend>
            <div className="flex flex-wrap gap-2">
              {COMMON_SYSTEMS.map((sys) => {
                const checked = selectedSystems.includes(sys);
                return (
                  <label
                    key={sys}
                    className="flex cursor-pointer items-center gap-1.5 rounded-md border bg-background px-2.5 py-1 text-caption"
                  >
                    <input
                      type="checkbox"
                      checked={checked}
                      onChange={() => toggleSystem(sys)}
                    />
                    <span className="font-mono">{sys}</span>
                  </label>
                );
              })}
            </div>
          </fieldset>

          <label className="flex flex-col gap-1">
            <span className="text-caption font-medium text-foreground">
              Capability labels <span className="font-normal text-muted-foreground">(optional, comma-separated)</span>
            </span>
            <input
              type="text"
              value={labelsInput}
              onChange={(e) => setLabelsInput(e.target.value)}
              placeholder="big-ram, nvme, gpu"
              className="rounded-md border bg-background px-2.5 py-1.5 font-mono text-caption"
            />
          </label>

          <div className="flex items-center justify-end gap-2">
            <Button type="button" size="sm" variant="ghost" onClick={() => setShowCreate(false)}>
              Cancel
            </Button>
            <Button type="submit" size="sm" disabled={submitting}>
              {submitting ? "Creating…" : "Create runner"}
            </Button>
          </div>
        </form>
      )}

      {loading ? (
        <p className="text-caption text-muted-foreground">Loading CI runners…</p>
      ) : !data || data.runners.length === 0 ? (
        <p className="text-caption text-muted-foreground">No runners registered.</p>
      ) : (
        <div className="overflow-hidden rounded-md border">
          <ul className="divide-y">
            {data.runners.map((runner) => {
              const [statusTone, statusLabel] = runner.stopped !== null
                ? ["danger", "Stopped"] as const
                : !runner.enabled
                  ? ["warning", "Paused"] as const
                  : runner.outdated
                    ? ["warning", "Outdated"] as const
                    : runner.online
                      ? ["success", "Online"] as const
                      : ["neutral", "Offline"] as const;
              const busy = busyId === runner.id;
              return (
                <li
                  key={runner.id}
                  className="flex flex-wrap items-start justify-between gap-3 px-3.5 py-3"
                >
                  <div className="flex min-w-0 flex-1 basis-64 flex-col gap-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-label font-semibold text-foreground">
                        {runner.name}
                      </span>
                      <Badge size="sm" tone={statusTone}>
                        <BadgeDot pulse={statusLabel === "Online"} />
                        {statusLabel}
                      </Badge>
                      {scope === "instance" && runner.trustedForEffects && (
                        <Badge size="sm" tone="warning">
                          runs effects
                        </Badge>
                      )}
                      <span className="font-mono text-caption text-muted-foreground">
                        {runner.activeJobs}/{runner.concurrency} slots
                      </span>
                    </div>
                    <div className="flex flex-wrap items-center gap-1.5">
                      {runner.systems.map((sys) => (
                        <Badge key={sys} size="sm" tone="accent">
                          <span className="font-mono">{sys}</span>
                        </Badge>
                      ))}
                      {runner.labels.map((label) => (
                        <Badge key={label} size="sm" tone="neutral">
                          <span className="font-mono">{label}</span>
                        </Badge>
                      ))}
                    </div>
                    <p className="flex flex-wrap items-center gap-x-2 text-caption text-muted-foreground">
                      {runner.lastSeenAt !== null ? (
                        <Time value={new Date(runner.lastSeenAt).toISOString()} prefix="last seen" />
                      ) : (
                        <span>never connected</span>
                      )}
                      {runner.imageId && (
                        <span>
                          · image <code className="font-mono">{runner.imageId.slice(0, 12)}</code>
                        </span>
                      )}
                      {runner.version && <span>· v{runner.version}</span>}
                      <span>· {runner.owner === null ? "registered on the server" : `@${runner.owner} answers for it`}</span>
                      {runner.pendingClears > 0 && (
                        <span title="It deletes them when it next connects.">
                          · old build caches to delete: {runner.pendingClears}
                        </span>
                      )}
                    </p>
                    {runner.stopped !== null && (
                      <p className="text-caption text-destructive">
                        {stopReason(runner.stopped, runner.owner)} Its checks stay pending until someone takes it over.
                      </p>
                    )}
                    {runner.stopped === null && runner.outdated && (
                      <p className="text-caption text-destructive">
                        Its version doesn&apos;t fit this server. Update shelter-runner.
                      </p>
                    )}
                  </div>
                  <div className="flex min-w-0 flex-wrap items-center gap-1.5">
                    {scope === "instance" && (
                      <Button
                        size="sm"
                        variant="ghost"
                        disabled={busy}
                        title="A runner that runs effects gets the secrets of every project's deployments."
                        onClick={() => handleTrust(runner)}
                      >
                        {runner.trustedForEffects ? "Stop effects" : "Allow effects"}
                      </Button>
                    )}
                    <Button
                      size="sm"
                      variant={runner.stopped !== null ? "secondary" : "ghost"}
                      disabled={busy}
                      title="You answer for the runner from then on, and it needs a new token."
                      onClick={() => handleTakeOver(runner)}
                    >
                      Take over
                    </Button>
                    <Button
                      size="sm"
                      variant="secondary"
                      disabled={busy}
                      onClick={() => handleToggle(runner)}
                    >
                      {runner.enabled ? "Pause" : "Resume"}
                    </Button>
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={busy}
                      onClick={() => handleDelete(runner)}
                    >
                      Revoke
                    </Button>
                  </div>
                </li>
              );
            })}
          </ul>
        </div>
      )}
    </SettingsSection>
  );
}
