"use client";

import * as React from "react";
import { type EvalCost, type ProposalNixImpact as NixImpactData, proposalNixImpact } from "$/ci_automation";
import type { NixosHostDiff } from "$/nix_nixos_diff";
import { type ProposalPinsView, proposalPins, updateProposalPin } from "$/proposals/pins";
import { ClosureDiffView } from "@/components/ci/closure-diff";
import { DrvDiffView } from "@/components/ci/drv-diff";
import { LockDiffCards } from "@/components/ci/lock-diff";
import { LiningFigures } from "@/components/lining-figures";
import { errorMessage } from "@/components/problem";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { ACCENT_LINK } from "@/components/text-links";
import { formatSeconds, formatSize, plural, shortId } from "@/lib/format";
import { changeHref, commitRev, projectHref, proposalHref } from "@/lib/project-route";

const changeTones = { added: "success", modified: "warning", removed: "danger" } as const;

const POLL_INTERVAL_MS = 5_000;

/** Smaller changes of the evaluation cost, in percent, are not highlighted. */
const NOTABLE_PERCENT = 5;

const counts = new Intl.NumberFormat("en-US");

/** How much more or less evaluating the tip costs than evaluating trunk. */
function EvalCostView({ cost }: { cost: EvalCost }) {
  const { before, after } = cost;
  const rows: Array<{ label: string; before: number; after: number; format: (n: number) => string }> = [
    ...(before.durationMs !== null && after.durationMs !== null
      ? [{ label: "Eval time", before: before.durationMs, after: after.durationMs, format: formatSeconds }]
      : []),
    { label: "Allocated", before: before.allocatedBytes, after: after.allocatedBytes, format: formatSize },
    { label: "Thunks", before: before.thunks, after: after.thunks, format: counts.format },
    { label: "Function calls", before: before.functionCalls, after: after.functionCalls, format: counts.format },
    ...(before.peakRssBytes !== null && after.peakRssBytes !== null
      ? [{ label: "Peak RSS", before: before.peakRssBytes, after: after.peakRssBytes, format: formatSize }]
      : []),
  ];
  return (
    <div className="flex min-w-0 flex-col gap-1.5 text-caption">
      <h3 className="font-semibold text-muted-foreground">Evaluation cost vs. trunk</h3>
      <dl className="flex flex-col gap-1">
        {rows.map((row) => {
          const percent = row.before === 0 ? null : ((row.after - row.before) / row.before) * 100;
          const rounded = percent === null ? null : Math.round(percent * 10) / 10;
          return (
            <div key={row.label} className="flex flex-wrap items-center gap-x-2 gap-y-0.5">
              <dt>{row.label}</dt>
              <dd className="flex flex-wrap items-center gap-x-2 gap-y-0.5">
                <span className="text-muted-foreground">
                  <LiningFigures>
                    {row.before === row.after
                      ? `${row.format(row.after)}, unchanged`
                      : `${row.format(row.before)} → ${row.format(row.after)}`}
                  </LiningFigures>
                </span>
                {rounded !== null && rounded !== 0 && (
                  <Badge
                    size="sm"
                    tone={
                      rounded >= NOTABLE_PERCENT ? "warning" : rounded <= -NOTABLE_PERCENT ? "success" : "neutral"
                    }
                  >
                    <LiningFigures>{`${rounded > 0 ? "+" : "−"}${counts.format(Math.abs(rounded))}%`}</LiningFigures>
                  </Badge>
                )}
              </dd>
            </div>
          );
        })}
      </dl>
    </div>
  );
}

/** Badges that a host shows before "Show all". */
const FIRST_HOST_CHANGES = 12;

/** Every difference of a NixOS host, as a badge each. */
function HostChanges({ host }: { host: NixosHostDiff }) {
  const [all, setAll] = React.useState(false);
  type Tone = React.ComponentProps<typeof Badge>["tone"];
  const badges: Array<{ tone: Tone; text: string }> = [];
  const add = (tone: Tone, label: string, items: ReadonlyArray<string | number>) => {
    for (const item of items) badges.push({ tone, text: `${label} ${item}` });
  };
  if (host.firewallEnableChanged !== null) {
    badges.push(
      host.firewallEnableChanged ? { tone: "success", text: "firewall on" } : { tone: "danger", text: "firewall off" },
    );
  }
  add("danger", "+TCP", host.openedTcpPorts);
  add("danger", "+UDP", host.openedUdpPorts);
  add("success", "-TCP", host.closedTcpPorts);
  add("success", "-UDP", host.closedUdpPorts);
  if (host.kernelChange !== null) badges.push({ tone: "accent", text: `kernel ${host.kernelChange}` });
  if (host.stateVersionChange !== null) {
    badges.push({ tone: "warning", text: `state version ${host.stateVersionChange}` });
  }
  add("warning", "restarts", host.restartedUnits);
  add("success", "adds", host.addedUnits);
  add("danger", "removes", host.removedUnits);
  add("warning", "modifies", host.modifiedEtcFiles);
  add("success", "adds", host.addedEtcFiles);
  add("danger", "removes", host.removedEtcFiles);
  for (const { kind, pname, oldVersion, newVersion } of host.updatedPackages) {
    if (kind === "updated") badges.push({ tone: "outline", text: `${pname} ${oldVersion ?? "?"} → ${newVersion ?? "?"}` });
    else if (kind === "added") badges.push({ tone: "success", text: `+${pname} ${newVersion ?? ""}`.trim() });
    else badges.push({ tone: "danger", text: `-${pname} ${oldVersion ?? ""}`.trim() });
  }
  const shown = all ? badges : badges.slice(0, FIRST_HOST_CHANGES);
  return (
    <div className="mt-1.5 flex max-h-80 flex-wrap gap-1.5 overflow-y-auto font-mono text-[11px]">
      {shown.map((badge, index) => (
        <Badge key={index} size="sm" tone={badge.tone} className="max-w-full break-all whitespace-normal">
          {badge.text}
        </Badge>
      ))}
      {shown.length < badges.length && (
        <Button type="button" size="sm" variant="ghost" onClick={() => setAll(true)}>
          Show all {badges.length}
        </Button>
      )}
    </div>
  );
}

/**
 * The CVEs that each changed package adds and fixes against trunk's build of it, and what could not
 * be compared. Packages without any CVE are left out.
 */
function CveChanges({ path, impact }: { path: string; impact: NixImpactData }) {
  const shown = impact.cveDiffs.filter(
    (diff) =>
      diff.added.length > 0 ||
      diff.removed.length > 0 ||
      diff.whitelistedCount > 0 ||
      diff.comparison === "no_baseline" ||
      diff.comparison === "not_scanned",
  );
  if (shown.length === 0 && impact.cveNote === null) return null;
  return (
    <div className="flex min-w-0 flex-col gap-1.5 text-caption">
      <h3 className="font-semibold text-muted-foreground">CVE changes vs. trunk</h3>
      {impact.cveNote !== null && (
        <p className="text-muted-foreground">
          {impact.cveScanned ? "Whitelist" : "Not scanned completely"}: {impact.cveNote}.
        </p>
      )}
      <ul className="flex flex-col gap-1">
        {shown.map((diff) => (
          <li key={`${diff.system}/${diff.attr}`} className="flex flex-col gap-0.5">
            <span className="text-muted-foreground">
              <span className="font-mono">
                packages.{diff.system}.{diff.attr}
              </span>
              {diff.whitelistedCount > 0 && ` (${diff.whitelistedCount} whitelisted)`}
              {diff.comparison === "new_package" && " · new package"}
              {diff.comparison === "not_scanned" && " · not scanned: no build of it was recorded"}
              {diff.comparison === "no_baseline" &&
                ` · no baseline: trunk's build of it wasn't recorded, ${
                  diff.total ? `so whether its ${diff.total} known ${plural(diff.total, "CVE")} came with this change is unknown` : "but it has no known CVEs"
                }`}
              {diff.baselineCommit !== null && (
                <>
                  {" · trunk's build at "}
                  <a className={ACCENT_LINK} href={changeHref(path, diff.baselineCommit)}>
                    {shortId(diff.baselineCommit)}
                  </a>
                </>
              )}
            </span>
            {diff.added.map((cve) => (
              <span key={`add-${cve.cveId}-${cve.package}-${cve.version}`} className="flex flex-wrap items-center gap-1.5 ps-2">
                <Badge size="sm" tone="danger">adds</Badge>
                <span className="font-mono font-semibold">{cve.cveId}</span>
                <span>({cve.package} {cve.version})</span>
              </span>
            ))}
            {diff.removed.map((cve) => (
              <span key={`rem-${cve.cveId}-${cve.package}-${cve.version}`} className="flex flex-wrap items-center gap-1.5 ps-2">
                <Badge size="sm" tone="success">fixes</Badge>
                <span className="font-mono">{cve.cveId}</span>
                <span className="text-muted-foreground">({cve.package} {cve.version})</span>
              </span>
            ))}
          </li>
        ))}
      </ul>
    </div>
  );
}

/**
 * Summarizes the Nix impact of a proposal tip against trunk(): lockfile input diffs, evaluated
 * output changes, per-output eval errors, evaluation cost, and runtime closure deltas. Asks again
 * while the tip's evaluation is queued or running.
 */
export function ProposalNixImpact({
  path,
  commit,
  proposalNumber,
}: {
  path: string;
  commit: string;
  proposalNumber?: number;
}) {
  const [impact, setImpact] = React.useState<NixImpactData | null>(null);
  const [pins, setPins] = React.useState<ProposalPinsView | null>(null);
  const [updatingPin, setUpdatingPin] = React.useState<string | null>(null);
  const [pinError, setPinError] = React.useState<string | null>(null);

  React.useEffect(() => {
    let active = true;
    let timer: number | undefined;
    const load = () => {
      proposalNixImpact(path, commit).then(
        (data) => {
          if (!active) return;
          setImpact(data);
          if (data.hasNix && data.evaluating) timer = window.setTimeout(load, POLL_INTERVAL_MS);
        },
        () => {},
      );
    };
    load();
    if (proposalNumber !== undefined) {
      proposalPins(path, proposalNumber).then(
        (data) => {
          if (active) setPins(data);
        },
        () => {},
      );
    }
    return () => {
      active = false;
      window.clearTimeout(timer);
    };
  }, [path, commit, proposalNumber]);

  const handleUpdatePin = async (input: string) => {
    if (proposalNumber === undefined) return;
    setUpdatingPin(input);
    setPinError(null);
    try {
      await updateProposalPin(path, proposalNumber, input);
      const refreshed = await proposalPins(path, proposalNumber);
      setPins(refreshed);
    } catch (err: unknown) {
      setPinError(errorMessage(err));
    } finally {
      setUpdatingPin(null);
    }
  };

  const hasPinnedProposals = pins !== null && pins.pins.some((p) => p.status !== "branch");
  if ((!impact || !impact.hasNix) && !hasPinnedProposals) return null;

  const hasLockDiffs = (impact?.lockDiffs.length ?? 0) > 0;
  const changes = impact?.outputChanges ?? null;
  const hasOutputChanges = changes !== null && changes.length > 0;
  const cveDiffs = impact?.cveDiffs ?? [];
  const totalAddedCves = cveDiffs.reduce((sum, d) => sum + d.added.length, 0);
  const changesPackages = changes?.some((change) => change.kind === "packages" && change.change !== "removed") ?? false;
  const flakeHref = projectHref(path, "/flake/[...rev]", { rev: [commitRev(commit)] });

  return (
    <Card className="min-w-0 gap-3 p-4">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="font-semibold">Nix impact</h2>
        {impact?.evaluating && (
          <Badge tone="neutral" size="sm">
            evaluating…
          </Badge>
        )}
        {impact && impact.headEvalErrors > 0 && (
          <Badge tone="danger" size="sm">
            {impact.headEvalErrors} eval {plural(impact.headEvalErrors, "error")}
          </Badge>
        )}
        {totalAddedCves > 0 && (
          <Badge tone="danger" size="sm">
            +{totalAddedCves} {plural(totalAddedCves, "CVE")}
          </Badge>
        )}
        {impact && (changesPackages || impact.cveNote !== null) && totalAddedCves === 0 && (
          <Badge tone={impact.cveScanned ? "success" : "neutral"} size="sm">
            {impact.cveScanned
              ? "no new CVEs"
              : impact.cveBuiltScanned
                ? "no new CVEs in built packages"
                : "CVEs not scanned"}
          </Badge>
        )}
        {changes !== null && (
          <Badge tone="outline" size="sm">
            {changes.length === 0
              ? "no output changes"
              : `${changes.length} changed ${plural(changes.length, "output")}`}
          </Badge>
        )}
        <div className="flex-1" />
        <a href={flakeHref} className={`text-caption ${ACCENT_LINK}`}>
          View Nix outputs →
        </a>
      </div>
      {impact?.outputHidden && <p className="text-caption text-muted-foreground">{impact.outputHidden}</p>}

      {pins && pins.pins.some((p) => p.status !== "branch") && (
        <div className="flex min-w-0 flex-col gap-1.5 text-caption">
          <h3 className="font-semibold text-muted-foreground">Pinned Shelter inputs</h3>
          <ul className="flex flex-col gap-1.5">
            {pins.pins
              .filter((p) => p.status !== "branch")
              .map((pin) => (
                <li key={pin.input} className="flex flex-wrap items-center justify-between gap-2 rounded-md border px-2.5 py-1.5">
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className="font-mono font-semibold">{pin.input}</span>
                      {pin.proposal_number !== null ? (
                        <a className={ACCENT_LINK} href={proposalHref(pin.project_path, pin.proposal_number)}>
                          {pin.summary}
                        </a>
                      ) : (
                        <span>{pin.summary}</span>
                      )}
                      {(pin.status === "dangling" || pin.status === "closed_proposal") && (
                        <Badge size="sm" tone="warning">warning</Badge>
                      )}
                    </div>
                    {pin.warning && <p className="text-muted-foreground">{pin.warning}</p>}
                  </div>
                  {pin.can_update && (
                    <Button
                      type="button"
                      size="sm"
                      variant="secondary"
                      disabled={updatingPin !== null}
                      onClick={() => void handleUpdatePin(pin.input)}
                    >
                      {updatingPin === pin.input ? "Updating…" : "Update pin"}
                    </Button>
                  )}
                </li>
              ))}
          </ul>
          {pinError && <p role="alert" className="text-destructive">{pinError}</p>}
        </div>
      )}

      {impact && hasOutputChanges && <CveChanges path={path} impact={impact} />}

      {hasLockDiffs && impact && <LockDiffCards diffs={impact.lockDiffs} />}

      {impact && impact.nixosDiffs.length > 0 && (
        <div className="flex min-w-0 flex-col gap-1.5 text-caption">
          <h3 className="font-semibold text-muted-foreground">NixOS system diff vs. trunk</h3>
          <ul className="flex flex-col gap-2">
            {impact.nixosDiffs.map((host) => (
              <li key={host.host} className="rounded-md border bg-card-muted px-3 py-2">
                <p className="font-medium text-foreground">{host.summaryLine}</p>
                <HostChanges host={host} />
                {host.truncated.length > 0 && (
                  <p className="mt-1.5 text-muted-foreground">
                    Not everything was compared: this host has more {host.truncated.join(", ")} than the evaluation
                    records, so there may be more changes.
                  </p>
                )}
              </li>
            ))}
          </ul>
        </div>
      )}

      {hasOutputChanges && changes && (
        <div className="flex min-w-0 flex-col gap-1.5 text-caption">
          <h3 className="font-semibold text-muted-foreground">Changed outputs vs. trunk</h3>
          <ul className="flex flex-col gap-1.5 font-mono">
            {changes.map((change) => (
              <li
                key={`${change.change}/${change.kind}/${change.system ?? ""}/${change.name}`}
                className="flex flex-col gap-1"
              >
                <span>
                  <Badge tone={changeTones[change.change]} size="sm">
                    {change.change}
                  </Badge>{" "}
                  {change.kind}
                  {change.system ? `.${change.system}` : ""}.{change.name}
                </span>
                {change.closureDiff && (
                  <div className="ps-2 font-sans">
                    <ClosureDiffView diff={change.closureDiff} />
                  </div>
                )}
                {change.drvDiff && (
                  <div className="ps-2 font-sans">
                    <DrvDiffView diff={change.drvDiff} />
                  </div>
                )}
                {change.drvDiffNote && (
                  <p className="ps-2 font-sans text-muted-foreground">{change.drvDiffNote}</p>
                )}
              </li>
            ))}
          </ul>
        </div>
      )}

      {impact?.evalCost && <EvalCostView cost={impact.evalCost} />}

      {!hasLockDiffs && !hasOutputChanges && !hasPinnedProposals && cveDiffs.length === 0 && (impact?.headEvalErrors ?? 0) === 0 && (
        <p className="text-caption text-muted-foreground">
          {changes !== null
            ? "No lockfile or evaluated output changes against trunk."
            : impact?.evaluating
              ? "No lockfile changes against trunk. The outputs are still being evaluated."
              : "No lockfile changes against trunk."}
        </p>
      )}
    </Card>
  );
}
