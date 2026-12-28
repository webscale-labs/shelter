"use client";

import * as React from "react";

import {
  type CiRunnerSummary,
  type CreatedCiRunner,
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
import { useLoad, useTask } from "@/components/requests";
import { SettingsSection } from "@/components/settings-nav";
import { Time } from "@/components/time";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Snippet } from "@/components/ui/snippet";
import { nixString, shellWord } from "@/lib/commands";

const COMMON_SYSTEMS = ["x86_64-linux", "aarch64-linux", "aarch64-darwin"];

/** The calls for the runners of the project at `path`, or for those of the server. */
function runnerCalls(path: string | null) {
  if (path === null) {
    return {
      list: instanceCiRunners,
      create: createInstanceCiRunner,
      takeOver: takeOverInstanceCiRunner,
      toggle: toggleInstanceCiRunner,
      remove: deleteInstanceCiRunner,
    };
  }
  return {
    list: () => projectCiRunners(path),
    create: (name: string, systems: string[], labels: string[], concurrency: number) =>
      createProjectCiRunner(path, name, systems, labels, concurrency),
    takeOver: (id: string) => takeOverProjectCiRunner(path, id),
    toggle: (id: string, enabled: boolean) => toggleProjectCiRunner(path, id, enabled),
    remove: (id: string) => deleteProjectCiRunner(path, id),
  };
}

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

function cliSnippet(origin: string, runner: CiRunnerSummary): string[] {
  const args = [
    `--server ${shellWord(origin)}`,
    "--token-file /run/credentials/shelter-runner/token",
    "--vmm /path/to/playpen-vmm",
    "--image /path/to/playpen-nix-image",
    "--state-dir /var/lib/shelter-runner",
    `--concurrency ${runner.concurrency}`,
    ...runner.labels.map((label) => `--label ${shellWord(label)}`),
  ];
  return ["shelter-runner \\", ...args.map((arg, index) => `  ${arg}${index < args.length - 1 ? " \\" : ""}`)];
}

function nixosSnippet(origin: string, runner: CiRunnerSummary): string[] {
  return [
    "# `inputs.shelter` is the flake of this Shelter server's version.",
    "imports = [ inputs.shelter.nixosModules.shelter-runner ];",
    "services.shelter-runner = {",
    "  enable = true;",
    `  serverUrl = ${nixString(origin)};`,
    "  # A file outside the Nix store, which every user can read.",
    '  tokenFile = "/run/secrets/shelter-runner-token";',
    `  concurrency = ${runner.concurrency};`,
    ...(runner.labels.length > 0 ? [`  labels = [ ${runner.labels.map(nixString).join(" ")} ];`] : []),
    "};",
  ];
}

/** The labels that a runner needs for the jobs of a project. */
function RequiredLabels({ path, labels, onSaved }: { path: string; labels: string[]; onSaved: () => void }) {
  const [text, setText] = React.useState(labels.join(", "));
  const { busy, error, run } = useTask();
  const save = (event: React.FormEvent) => {
    event.preventDefault();
    void run(async () => {
      setText((await setProjectCiLabels(path, text.split(","))).join(", "));
      onSaved();
    });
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
          onChange={(event) => setText(event.target.value)}
          placeholder="none"
          className="rounded-md border bg-background px-2.5 py-1.5 font-mono text-caption"
        />
      </label>
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="text-caption text-muted-foreground">
          The server&apos;s own runner has no labels.
        </span>
        <Button type="submit" size="sm" variant="secondary" disabled={busy}>
          {busy ? "Saving…" : "Save labels"}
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

const NEW_RUNNER = { name: "", systems: ["x86_64-linux"], labels: "", concurrency: "1" };

/** Manages the `shelter-runner` machines of the project at `path`, or without one those of the server. */
export function CiRunnersSection({ path }: { path: string | null }) {
  const calls = runnerCalls(path);
  const { data, error: loadError, reload } = useLoad(calls.list, [path]);
  const { running, error, run } = useTask();
  // The form and its call live here, so that closing the form loses neither.
  const [creating, setCreating] = React.useState(false);
  const [form, setForm] = React.useState(NEW_RUNNER);
  /** The runner whose token shows, and whether it is one that was taken over. */
  const [issued, setIssued] = React.useState<{ created: CreatedCiRunner; takenOver: boolean } | null>(null);
  const problem = error ?? loadError;

  const create = () =>
    run(async () => {
      const name = form.name.trim();
      if (!name) throw new Error("Enter a name for this runner.");
      const created = await calls.create(
        name,
        form.systems.length > 0 ? form.systems : NEW_RUNNER.systems,
        form.labels.split(",").map((label) => label.trim()).filter(Boolean),
        Math.max(1, Math.min(64, Number.parseInt(form.concurrency, 10) || 1)),
      );
      setIssued({ created, takenOver: false });
      setCreating(false);
      setForm(({ systems }) => ({ ...NEW_RUNNER, systems }));
      reload();
    }, "create");

  return (
    <SettingsSection
      id="ci-runners"
      title={path === null ? "Instance CI runners" : "CI runners"}
      description={
        <p className="text-caption text-muted-foreground">
          {path === null
            ? "These take jobs of all projects."
            : "These take jobs of this project only. A runner stops when whoever registered it no longer maintains the project."}
        </p>
      }
      action={
        <Button size="sm" onClick={() => setCreating((open) => !open)}>
          {creating ? "Cancel" : "Add runner"}
        </Button>
      }
    >
      {problem && (
        <p role="alert" className="text-caption text-destructive">
          {problem}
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

      {issued && (
        <IssuedToken
          key={issued.created.token}
          origin={data?.origin ?? "https://shelter.example"}
          created={issued.created}
          takenOver={issued.takenOver}
          onDismiss={() => setIssued(null)}
        />
      )}

      {path !== null && data && <RequiredLabels path={path} labels={data.requiredLabels} onSaved={reload} />}

      {creating && (
        <CreateRunner
          form={form}
          edit={(change) => setForm((all) => ({ ...all, ...change }))}
          busy={running.has("create")}
          onSubmit={() => void create()}
          onCancel={() => setCreating(false)}
        />
      )}

      {data === undefined ? (
        !loadError && <p className="text-caption text-muted-foreground">Loading CI runners…</p>
      ) : data.runners.length === 0 ? (
        <p className="text-caption text-muted-foreground">No runners registered.</p>
      ) : (
        <ul className="divide-y overflow-hidden rounded-md border">
          {data.runners.map((runner) => {
            const act = (task: () => Promise<void>) => void run(async () => {
              await task();
              reload();
            }, runner.id);
            const busy = running.has(runner.id);
            return (
              <li key={runner.id} className="flex flex-wrap items-start justify-between gap-3 px-3.5 py-3">
                <RunnerDetails runner={runner} instance={path === null} />
                <div className="flex min-w-0 flex-wrap items-center gap-1.5">
                  {path === null && (
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={busy}
                      title="A runner that runs effects gets the secrets of every project's deployments."
                      onClick={() => act(async () => {
                        await setInstanceCiRunnerEffectsTrust(runner.id, !runner.trustedForEffects);
                      })}
                    >
                      {runner.trustedForEffects ? "Stop effects" : "Allow effects"}
                    </Button>
                  )}
                  <Button
                    size="sm"
                    variant={runner.stopped !== null ? "secondary" : "ghost"}
                    disabled={busy}
                    title="You answer for the runner from then on, and it needs a new token."
                    onClick={() => act(async () => setIssued({ created: await calls.takeOver(runner.id), takenOver: true }))}
                  >
                    Take over
                  </Button>
                  <Button
                    size="sm"
                    variant="secondary"
                    disabled={busy}
                    onClick={() => act(async () => {
                      await calls.toggle(runner.id, !runner.enabled);
                    })}
                  >
                    {runner.enabled ? "Pause" : "Resume"}
                  </Button>
                  <Button
                    size="sm"
                    variant="ghost"
                    disabled={busy}
                    onClick={() => act(async () => {
                      await calls.remove(runner.id);
                      if (issued?.created.runner.id === runner.id) setIssued(null);
                    })}
                  >
                    Revoke
                  </Button>
                </div>
              </li>
            );
          })}
        </ul>
      )}
    </SettingsSection>
  );
}

/** The token of a new or taken over runner, shown once, and how to start the runner with it. */
function IssuedToken({ origin, created, takenOver, onDismiss }: {
  origin: string;
  created: CreatedCiRunner;
  takenOver: boolean;
  onDismiss: () => void;
}) {
  const [copied, setCopied] = React.useState(false);
  const [tab, setTab] = React.useState<"cli" | "nixos">("cli");
  return (
    <div className="flex flex-col gap-2.5 rounded-md border border-primary/40 bg-secondary/40 p-3.5">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <Badge size="sm" tone="success">{takenOver ? "Runner taken over" : "Runner registered"}</Badge>
          <span className="text-label font-semibold">{created.runner.name}</span>
        </div>
        <Button size="sm" variant="ghost" onClick={onDismiss}>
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
        <Button
          size="sm"
          variant="secondary"
          onClick={() => void navigator.clipboard.writeText(created.token).then(() => setCopied(true))}
        >
          {copied ? "Copied" : "Copy token"}
        </Button>
      </div>
      <div className="flex items-center gap-1.5 pt-1">
        <Button size="sm" variant={tab === "cli" ? "secondary" : "ghost"} onClick={() => setTab("cli")}>
          CLI command
        </Button>
        <Button size="sm" variant={tab === "nixos" ? "secondary" : "ghost"} onClick={() => setTab("nixos")}>
          NixOS module
        </Button>
      </div>
      <Snippet lines={(tab === "cli" ? cliSnippet : nixosSnippet)(origin, created.runner)} />
    </div>
  );
}

const fieldClass = "rounded-md border bg-background px-2.5 py-1.5";

function CreateRunner({ form: { name, systems, labels, concurrency }, edit, busy, onSubmit, onCancel }: {
  form: typeof NEW_RUNNER;
  edit: (change: Partial<typeof NEW_RUNNER>) => void;
  busy: boolean;
  onSubmit: () => void;
  onCancel: () => void;
}) {
  return (
    <form
      onSubmit={(event) => {
        event.preventDefault();
        onSubmit();
      }}
      className="flex flex-col gap-3 rounded-md border bg-secondary/20 p-3.5"
    >
      <div className="grid gap-3 sm:grid-cols-2">
        <label className="flex flex-col gap-1">
          <span className="text-caption font-medium text-foreground">Runner name</span>
          <input
            type="text"
            value={name}
            onChange={(event) => edit({ name: event.target.value })}
            placeholder="hetzner-arm-1"
            className={`${fieldClass} text-label`}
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
            onChange={(event) => edit({ concurrency: event.target.value })}
            className={`${fieldClass} text-label`}
          />
        </label>
      </div>

      <fieldset className="flex flex-col gap-1.5">
        <legend className="text-caption font-medium text-foreground">Nix systems</legend>
        <div className="flex flex-wrap gap-2">
          {COMMON_SYSTEMS.map((system) => (
            <label
              key={system}
              className="flex cursor-pointer items-center gap-1.5 rounded-md border bg-background px-2.5 py-1 text-caption"
            >
              <input
                type="checkbox"
                checked={systems.includes(system)}
                onChange={(event) =>
                  edit({ systems: event.target.checked ? [...systems, system] : systems.filter((item) => item !== system) })
                }
              />
              <span className="font-mono">{system}</span>
            </label>
          ))}
        </div>
      </fieldset>

      <label className="flex flex-col gap-1">
        <span className="text-caption font-medium text-foreground">
          Capability labels <span className="font-normal text-muted-foreground">(optional, comma-separated)</span>
        </span>
        <input
          type="text"
          value={labels}
          onChange={(event) => edit({ labels: event.target.value })}
          placeholder="big-ram, nvme, gpu"
          className={`${fieldClass} font-mono text-caption`}
        />
      </label>

      <div className="flex items-center justify-end gap-2">
        <Button type="button" size="sm" variant="ghost" onClick={onCancel}>
          Cancel
        </Button>
        <Button type="submit" size="sm" disabled={busy}>
          {busy ? "Creating…" : "Create runner"}
        </Button>
      </div>
    </form>
  );
}

function runnerStatus(runner: CiRunnerSummary) {
  if (runner.stopped !== null) return { tone: "danger", label: "Stopped" } as const;
  if (!runner.enabled) return { tone: "warning", label: "Paused" } as const;
  if (runner.outdated) return { tone: "warning", label: "Outdated" } as const;
  if (runner.online) return { tone: "success", label: "Online" } as const;
  return { tone: "neutral", label: "Offline" } as const;
}

function RunnerDetails({ runner, instance }: { runner: CiRunnerSummary; instance: boolean }) {
  const status = runnerStatus(runner);
  return (
    <div className="flex min-w-0 flex-1 basis-64 flex-col gap-1">
      <div className="flex flex-wrap items-center gap-2">
        <span className="text-label font-semibold text-foreground">
          {runner.name}
        </span>
        <Badge size="sm" tone={status.tone}>
          <BadgeDot pulse={status.label === "Online"} />
          {status.label}
        </Badge>
        {instance && runner.trustedForEffects && (
          <Badge size="sm" tone="warning">
            runs effects
          </Badge>
        )}
        <span className="font-mono text-caption text-muted-foreground">
          {runner.activeJobs}/{runner.concurrency} slots
        </span>
      </div>
      <div className="flex flex-wrap items-center gap-1.5">
        {runner.systems.map((system) => (
          <Badge key={system} size="sm" tone="accent">
            <span className="font-mono">{system}</span>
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
      {runner.stopped !== null ? (
        <p className="text-caption text-destructive">
          {stopReason(runner.stopped, runner.owner)} Its checks stay pending until someone takes it over.
        </p>
      ) : runner.outdated && (
        <p className="text-caption text-destructive">
          Its version doesn&apos;t fit this server. Update shelter-runner.
        </p>
      )}
    </div>
  );
}
