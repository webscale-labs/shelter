"use client";

import * as React from "react";
import { navigate } from "@treatjs/client";
import { retryProjectEffect } from "$/ci_effects";
import { startScratchRun } from "$/ci_scratch";
import { type ProjectNixosFleet, projectNixosFleet } from "$/nix_nixos_diff";
import { errorMessage } from "@/components/problem";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Snippet } from "@/components/ui/snippet";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { copyWithToast } from "@/lib/clipboard";
import { shortId } from "@/lib/format";
import { changeHref, scratchHref } from "@/lib/project-route";

/**
 * Fleet / Nodes card automatically rendered on a project's Flake page when `nixosConfigurations`
 * exist. Shows host architecture, deployed commit vs. trunk, pending semantic NixOS diff, SSH CA
 * readiness with a copyable NixOS snippet, and 1-click Dry-activate (scratch) / Deploy controls.
 */
export function FlakeFleetCard({ path }: { path: string }) {
  const [fleet, setFleet] = React.useState<ProjectNixosFleet | null>(null);
  const [busyHost, setBusyHost] = React.useState<string | null>(null);
  const [actionError, setActionError] = React.useState<string | null>(null);

  React.useEffect(() => {
    let active = true;
    projectNixosFleet(path).then(
      (data) => {
        if (active) setFleet(data);
      },
      () => {},
    );
    return () => {
      active = false;
    };
  }, [path]);

  if (!fleet || fleet.hosts.length === 0) {
    return null;
  }

  const handleDryActivate = async (host: string) => {
    if (!fleet.trunkCommit) return;
    setBusyHost(`dry:${host}`);
    setActionError(null);
    try {
      const created = await startScratchRun(path, fleet.trunkCommit, fleet.trunkCommit.slice(0, 32), true);
      void navigate(scratchHref(path, created.id));
    } catch (err) {
      setActionError(errorMessage(err));
    } finally {
      setBusyHost(null);
    }
  };

  const handleDeploy = async (host: string, effectId: number | null) => {
    if (!effectId) return;
    setBusyHost(`deploy:${host}`);
    setActionError(null);
    try {
      await retryProjectEffect(path, effectId);
      const next = await projectNixosFleet(path);
      setFleet(next);
    } catch (err) {
      setActionError(errorMessage(err));
    } finally {
      setBusyHost(null);
    }
  };

  return (
    <Card className="min-w-0 gap-3 p-4">
      <div className="flex min-w-0 flex-wrap items-center gap-2">
        <h2 className="text-label font-bold text-foreground">Fleet / NixOS Nodes</h2>
        <Badge size="sm" tone="outline">
          {fleet.hosts.length} {fleet.hosts.length === 1 ? "host" : "hosts"}
        </Badge>
        <Badge size="sm" tone={fleet.sshCaConfigured ? "success" : "neutral"}>
          {fleet.sshCaConfigured ? "SSH CA configured" : "SSH CA not set"}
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
            <TableHead className="text-foreground">Arch</TableHead>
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
                <TableCell className="font-mono text-caption text-muted-foreground">{host.system}</TableCell>
                <TableCell className="text-caption">
                  {host.lastDeployedCommit ? (
                    <span className="inline-flex flex-wrap items-center gap-1.5">
                      <Badge size="sm" tone={host.isBehindTrunk ? "warning" : "success"}>
                        {host.isBehindTrunk ? "behind trunk" : "up to date"}
                      </Badge>
                      <a
                        href={changeHref(path, host.lastDeployedCommit)}
                        className="font-mono text-muted-foreground hover:text-foreground hover:underline"
                      >
                        {shortId(host.lastDeployedCommit)}
                      </a>
                    </span>
                  ) : (
                    <span className="text-muted-foreground">Not yet deployed</span>
                  )}
                </TableCell>
                <TableCell className="hidden text-caption text-muted-foreground md:table-cell">
                  {[
                    host.kernelVersion ? `Linux ${host.kernelVersion}` : null,
                    host.unitCount > 0 ? `${host.unitCount} units` : null,
                    host.openTcpPorts.length > 0 ? `TCP ${host.openTcpPorts.slice(0, 4).join(",")}` : null,
                  ]
                    .filter(Boolean)
                    .join(" · ") || "—"}
                </TableCell>
                <TableCell className="text-end">
                  <div className="inline-flex flex-wrap justify-end gap-1.5">
                    {fleet.trunkCommit && (
                      <Button
                        type="button"
                        size="sm"
                        variant="secondary"
                        disabled={busyHost !== null}
                        onClick={() => void handleDryActivate(host.host)}
                      >
                        {busyHost === `dry:${host.host}` ? "Starting…" : "Dry-activate"}
                      </Button>
                    )}
                    {fleet.canMaintain && host.lastDeployEffectId !== null && (
                      <Button
                        type="button"
                        size="sm"
                        disabled={busyHost !== null}
                        onClick={() => void handleDeploy(host.host, host.lastDeployEffectId)}
                      >
                        {busyHost === `deploy:${host.host}` ? "Queueing…" : "Deploy"}
                      </Button>
                    )}
                  </div>
                </TableCell>
              </TableRow>
              {host.pendingDiff && (
                <TableRow className="bg-card-muted/40">
                  <TableCell colSpan={5} className="py-1.5 text-caption text-muted-foreground">
                    <span className="font-semibold text-foreground">Pending diff: </span>
                    {host.pendingDiff.summaryLine}
                  </TableCell>
                </TableRow>
              )}
            </React.Fragment>
          ))}
        </TableBody>
      </Table>

      <details className="text-caption">
        <summary className="cursor-pointer text-muted-foreground hover:text-foreground">
          NixOS SSH CA setup snippet ({fleet.sshCaConfigured ? "active key" : "module config"})
        </summary>
        <div className="mt-2 flex flex-col gap-1.5">
          <Snippet lines={fleet.nixosCaSnippet.split("\n")} />
          <Button
            type="button"
            size="sm"
            variant="ghost"
            className="self-start"
            onClick={() => copyWithToast(fleet.nixosCaSnippet, "Copied NixOS SSH CA snippet")}
          >
            Copy snippet
          </Button>
        </div>
      </details>
    </Card>
  );
}
