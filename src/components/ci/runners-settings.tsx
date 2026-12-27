"use client";

import * as React from "react";

import {
  type CiRunnerSummary,
  type CreatedCiRunner,
  type RunnerListResponse,
  createInstanceCiRunner,
  createProjectCiRunner,
  deleteInstanceCiRunner,
  deleteProjectCiRunner,
  instanceCiRunners,
  projectCiRunners,
  setInstanceCiRunnerEffectsTrust,
  toggleInstanceCiRunner,
  toggleProjectCiRunner,
} from "$/ci_runners";
import { errorMessage } from "@/components/problem";
import { SettingsSection } from "@/components/settings-nav";
import { Time } from "@/components/time";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";

const COMMON_SYSTEMS = ["x86_64-linux", "aarch64-linux", "aarch64-darwin"] as const;

type Props =
  | { scope: "instance"; path?: undefined }
  | { scope: "project"; path: string };

function buildCliSnippet(origin: string, runner: CiRunnerSummary): string {
  const lines = [
    "shelter-runner \\",
    `  --server ${origin} \\`,
    "  --token-file /run/credentials/shelter-runner/token \\",
    "  --vmm /path/to/playpen-vmm \\",
    "  --image /path/to/playpen-nix-image \\",
    "  --state-dir /var/lib/shelter-runner \\",
    `  --concurrency ${runner.concurrency}`,
  ];
  for (const label of runner.labels) {
    lines[lines.length - 1] += " \\";
    lines.push(`  --label ${label}`);
  }
  return lines.join("\n");
}

function buildNixosSnippet(origin: string, runner: CiRunnerSummary): string {
  const sys = runner.systems[0] ?? "x86_64-linux";
  const labels =
    runner.labels.length > 0
      ? `[ ${runner.labels.map((l) => `"${l}"`).join(" ")} ]`
      : "[ ]";
  return [
    "services.shelter-runner = {",
    "  enable = true;",
    `  serverUrl = "${origin}";`,
    '  tokenFile = "/run/secrets/shelter-runner-token";',
    `  vmm = inputs.shelter.ci-guest.${sys}.vmm + "/bin/playpen-vmm";`,
    `  image = inputs.shelter.ci-guest.${sys}.image;`,
    `  labels = ${labels};`,
    `  concurrency = ${runner.concurrency};`,
    "};",
  ].join("\n");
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
            ? "Register remote shelter-runner daemons to execute sandboxed Nix evaluations, proposal checks, and multi-architecture trunk builds across all projects. Runners connect outbound over HTTPS and never receive the binary cache signing key."
            : "Register dedicated shelter-runner daemons scoped strictly to this project. Project runners only ever claim jobs for this repository and can advertise custom architectures (such as aarch64-linux) or hardware capability labels."}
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
            in-process runner active
          </Badge>
          <span className="text-muted-foreground">
            This server also runs a local <code className="font-mono">x86_64-linux</code> Playpen slot alongside remote runners.
          </span>
        </div>
      )}

      {created && (
        <div className="flex flex-col gap-2.5 rounded-md border border-primary/40 bg-secondary/40 p-3.5">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <Badge size="sm" tone="success">Runner registered</Badge>
              <span className="text-label font-semibold">{created.runner.name}</span>
            </div>
            <Button size="sm" variant="ghost" onClick={() => setCreated(null)}>
              Dismiss
            </Button>
          </div>
          <p className="text-caption text-muted-foreground">
            Save this enrollment token now — it is hashed on the server and will not be shown again.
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
          <pre className="overflow-x-auto rounded border bg-background p-2.5 font-mono text-caption text-foreground">
            {snippetTab === "cli"
              ? buildCliSnippet(origin, created.runner)
              : buildNixosSnippet(origin, created.runner)}
          </pre>
        </div>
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
        <p className="text-caption text-muted-foreground">
          No remote CI runners registered yet. Click <strong>Add runner</strong> to mint an enrollment token.
        </p>
      ) : (
        <div className="overflow-hidden rounded-md border">
          <ul className="divide-y">
            {data.runners.map((runner) => {
              const statusTone = !runner.enabled
                ? "warning"
                : runner.online
                  ? "success"
                  : "neutral";
              const statusLabel = !runner.enabled
                ? "Paused"
                : runner.online
                  ? "Online"
                  : "Offline";
              const busy = busyId === runner.id;
              return (
                <li
                  key={runner.id}
                  className="flex flex-wrap items-start justify-between gap-3 px-3.5 py-3"
                >
                  <div className="flex min-w-0 flex-1 flex-col gap-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-label font-semibold text-foreground">
                        {runner.name}
                      </span>
                      <Badge size="sm" tone={statusTone}>
                        <BadgeDot pulse={runner.enabled && runner.online} />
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
                    </p>
                  </div>
                  <div className="flex shrink-0 items-center gap-1.5">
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
