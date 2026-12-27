"use client";

import * as React from "react";
import { navigate } from "@treatjs/client";
import { deployProjectHost } from "$/ci_effects";
import { startScratchRun } from "$/ci_scratch";
import { type NixosFleetHost, type ProjectNixosFleet, projectNixosFleet } from "$/nix_nixos_diff";
import { announceEffects, useEffectsChanged } from "@/components/ci/flake-effects";
import { errorMessage } from "@/components/problem";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Snippet } from "@/components/ui/snippet";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { copyWithToast } from "@/lib/clipboard";
import { plural, shortId } from "@/lib/format";
import { changeHref, scratchHref } from "@/lib/project-route";

/** Counting stops at this many commits (`MAX_BEHIND` in `nix_nixos_diff.rs`). */
const MAX_BEHIND = 100;

/** While a deployment runs, how often to look for its end. */
const POLL_MS = 5_000;

function DeployStatus({ path, host }: { path: string; host: NixosFleetHost }) {
  const behind = host.commitsBehind;
  if (host.lastDeployedCommit === null) {
    return (
      <span className="inline-flex flex-wrap items-center gap-1.5 text-muted-foreground">
        {host.deploying && <Badge size="sm" tone="warning">deploying</Badge>}
        <span title="Shelter knows of deployments by effects whose shelterHosts names the host.">Unknown</span>
      </span>
    );
  }
  return (
    <span className="inline-flex flex-wrap items-center gap-1.5">
      {host.deploying && <Badge size="sm" tone="warning">deploying</Badge>}
      {behind === null ? (
        <Badge size="sm" tone="neutral">commit not on this server</Badge>
      ) : behind === 0 ? (
        <Badge size="sm" tone="success">up to date</Badge>
      ) : (
        <Badge size="sm" tone="warning">
          {behind >= MAX_BEHIND ? `${MAX_BEHIND}+` : behind} {behind === 1 ? "commit" : "commits"} behind
        </Badge>
      )}
      <a
        href={changeHref(path, host.lastDeployedCommit)}
        className="font-mono text-muted-foreground hover:text-foreground hover:underline"
      >
        {shortId(host.lastDeployedCommit)}
      </a>
      {host.lastDeployedAt && <Time value={host.lastDeployedAt} className="text-muted-foreground" />}
    </span>
  );
}

/**
 * The project's `nixosConfigurations` on trunk: what of trunk each host runs, what its next deployment
 * changes, and buttons that deploy it or dry-activate it in a scratch run. A host has them when a push
 * effect names it in `shelterHosts`.
 */
export function FlakeFleetCard({ path }: { path: string }) {
  const [fleet, setFleet] = React.useState<ProjectNixosFleet | null>(null);
  const [loadError, setLoadError] = React.useState<string | null>(null);
  const [version, setVersion] = React.useState(0);
  const [busyHost, setBusyHost] = React.useState<string | null>(null);
  const [actionError, setActionError] = React.useState<string | null>(null);

  const reload = React.useCallback(() => setVersion((current) => current + 1), []);
  useEffectsChanged(reload);
  React.useEffect(() => {
    let active = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    projectNixosFleet(path).then(
      (data) => {
        if (!active) return;
        setFleet(data);
        setLoadError(null);
        if (data.hosts.some((host) => host.deploying)) {
          timer = setTimeout(reload, POLL_MS);
        }
      },
      (err: unknown) => {
        if (active) setLoadError(errorMessage(err));
      },
    );
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [path, version, reload]);

  if (loadError !== null && fleet === null) {
    return (
      <Card className="min-w-0 gap-3">
        <h2 className="text-label font-bold text-foreground">Fleet / NixOS Nodes</h2>
        <p role="alert" className="text-caption text-destructive">
          The hosts could not be loaded: {loadError}
        </p>
      </Card>
    );
  }
  if (!fleet || fleet.hosts.length === 0) {
    return null;
  }

  const handleDryActivate = async (host: string, effect: string) => {
    if (fleet.trunkCommit === null || fleet.trunkChange === null) return;
    setBusyHost(`dry:${host}`);
    setActionError(null);
    try {
      const created = await startScratchRun(path, fleet.trunkCommit, fleet.trunkChange, true, effect);
      void navigate(scratchHref(path, created.id));
    } catch (err) {
      setActionError(errorMessage(err));
    } finally {
      setBusyHost(null);
    }
  };

  const handleDeploy = async (host: string) => {
    setBusyHost(`deploy:${host}`);
    setActionError(null);
    try {
      await deployProjectHost(path, host);
      announceEffects();
    } catch (err) {
      setActionError(errorMessage(err));
    } finally {
      setBusyHost(null);
    }
  };

  const snippet = fleet.nixosCaSnippet;
  return (
    <Card className="min-w-0 gap-3">
      <div className="flex min-w-0 flex-wrap items-center gap-2">
        <h2 className="text-label font-bold text-foreground">Fleet / NixOS Nodes</h2>
        <Badge size="sm" tone="outline">
          {fleet.hosts.length} {fleet.hosts.length === 1 ? "host" : "hosts"}
        </Badge>
        <Badge size="sm" tone={snippet !== null ? "success" : "neutral"}>
          {snippet !== null ? "SSH CA created" : "No SSH CA yet"}
        </Badge>
      </div>

      {actionError && (
        <p role="alert" className="text-caption text-destructive">
          {actionError}
        </p>
      )}

      <Table>
        <TableHeader>
          <TableRow>
            <TableHead className="text-foreground">Host</TableHead>
            <TableHead className="hidden text-foreground sm:table-cell">Arch</TableHead>
            <TableHead className="text-foreground">Deploy status</TableHead>
            <TableHead className="hidden text-foreground md:table-cell">System</TableHead>
            <TableHead className="text-end text-foreground">Actions</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {fleet.hosts.map((host) => (
            <React.Fragment key={host.host}>
              <TableRow>
                <TableCell className="font-mono font-semibold text-foreground">{host.host}</TableCell>
                <TableCell className="hidden font-mono text-caption text-muted-foreground sm:table-cell">{host.system ?? "—"}</TableCell>
                <TableCell className="py-1.5 text-caption">
                  <DeployStatus path={path} host={host} />
                </TableCell>
                <TableCell className="hidden text-caption text-muted-foreground md:table-cell">
                  {[
                    host.kernelVersion ? `Linux ${host.kernelVersion}` : null,
                    host.unitCount > 0 ? `${host.unitCount}${host.moreUnits ? "+" : ""} ${plural(host.unitCount, "unit")}` : null,
                    host.openTcpPorts.length > 0 ? `TCP ${host.openTcpPorts.slice(0, 4).join(", ")}` : null,
                  ]
                    .filter(Boolean)
                    .join(" · ") || "—"}
                </TableCell>
                <TableCell className="py-1.5 text-end whitespace-normal">
                  <div className="inline-flex justify-end gap-1.5 max-sm:flex-col">
                    {host.deployEffect === null ? (
                      <span className="text-caption text-muted-foreground">No effect deploys it</span>
                    ) : (
                      <DeployButtons
                        host={host.host}
                        effect={host.deployEffect}
                        busyHost={busyHost}
                        onDryActivate={handleDryActivate}
                        onDeploy={fleet.canMaintain && !host.deploying ? handleDeploy : null}
                      />
                    )}
                  </div>
                </TableCell>
              </TableRow>
              {host.pendingDiff && (
                <TableRow className="bg-card-muted/40">
                  <TableCell colSpan={5} className="py-1.5 text-caption whitespace-normal text-muted-foreground">
                    <span className="font-semibold text-foreground">Pending diff: </span>
                    {host.pendingDiff.summaryLine}
                  </TableCell>
                </TableRow>
              )}
            </React.Fragment>
          ))}
        </TableBody>
      </Table>

      {snippet === null ? (
        fleet.canMaintain && (
          <p className="text-caption text-muted-foreground">
            Open “Deploy &amp; effects” in the project&apos;s settings to create the SSH CA that the hosts trust.
          </p>
        )
      ) : (
        <details className="text-caption">
          <summary className="cursor-pointer text-muted-foreground hover:text-foreground">
            NixOS configuration that lets deployments log in
          </summary>
          <div className="mt-2 flex flex-col gap-1.5">
            <Snippet lines={snippet.split("\n")} />
            <Button
              type="button"
              size="sm"
              variant="ghost"
              className="self-start"
              onClick={() => copyWithToast(snippet, "Copied NixOS SSH CA snippet")}
            >
              Copy snippet
            </Button>
          </div>
        </details>
      )}
    </Card>
  );
}

function DeployButtons(props: {
  host: string;
  effect: string;
  busyHost: string | null;
  onDryActivate: (host: string, effect: string) => Promise<void>;
  onDeploy: ((host: string) => Promise<void>) | null;
}) {
  const { host, effect, busyHost, onDryActivate, onDeploy } = props;
  return (
    <>
      <Button
        type="button"
        size="sm"
        variant="secondary"
        disabled={busyHost !== null}
        title={`Dry-runs ${effect} at trunk in a scratch run`}
        onClick={() => void onDryActivate(host, effect)}
      >
        {busyHost === `dry:${host}` ? "Starting…" : "Dry-activate"}
      </Button>
      {onDeploy && (
        <Button
          type="button"
          size="sm"
          disabled={busyHost !== null}
          title={`Runs ${effect} at trunk`}
          onClick={() => void onDeploy(host)}
        >
          {busyHost === `deploy:${host}` ? "Queueing…" : "Deploy"}
        </Button>
      )}
    </>
  );
}
