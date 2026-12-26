"use client";

import * as React from "react";
import { type EvalCost, type ProposalNixImpact as NixImpactData, proposalNixImpact } from "$/ci_automation";
import { ClosureDiffView } from "@/components/ci/closure-diff";
import { DrvDiffView } from "@/components/ci/drv-diff";
import { LockDiffCards } from "@/components/ci/lock-diff";
import { LiningFigures } from "@/components/lining-figures";
import { Badge } from "@/components/ui/badge";
import { Card } from "@/components/ui/card";
import { ACCENT_LINK } from "@/components/text-links";
import { formatSize, plural } from "@/lib/format";
import { commitRev, projectHref } from "@/lib/project-route";

const changeTones = { added: "success", modified: "warning", removed: "danger" } as const;

const POLL_INTERVAL_MS = 5_000;

/** Smaller changes of the evaluation cost, in percent, are not highlighted. */
const NOTABLE_PERCENT = 5;

const counts = new Intl.NumberFormat("en-US");

/** How much more or less evaluating the tip costs than evaluating trunk. */
function EvalCostView({ cost }: { cost: EvalCost }) {
  const { before, after } = cost;
  const rows = [
    { label: "Allocated", before: before.allocatedBytes, after: after.allocatedBytes, format: formatSize },
    { label: "Thunks", before: before.thunks, after: after.thunks, format: counts.format },
    { label: "Function calls", before: before.functionCalls, after: after.functionCalls, format: counts.format },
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

/**
 * Summarizes the Nix impact of a proposal tip against trunk(): lockfile input diffs, evaluated
 * output changes, per-output eval errors, evaluation cost, and runtime closure deltas. Asks again
 * while the tip's evaluation is queued or running.
 */
export function ProposalNixImpact({ path, commit }: { path: string; commit: string }) {
  const [impact, setImpact] = React.useState<NixImpactData | null>(null);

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
    return () => {
      active = false;
      window.clearTimeout(timer);
    };
  }, [path, commit]);

  if (!impact || !impact.hasNix) return null;

  const hasLockDiffs = impact.lockDiffs.length > 0;
  const changes = impact.outputChanges;
  const hasOutputChanges = changes !== null && changes.length > 0;
  const flakeHref = projectHref(path, "/flake/[...rev]", { rev: [commitRev(commit)] });

  return (
    <Card className="min-w-0 gap-3 p-4">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="font-semibold">Nix impact</h2>
        {impact.evaluating && (
          <Badge tone="neutral" size="sm">
            evaluating…
          </Badge>
        )}
        {impact.headEvalErrors > 0 && (
          <Badge tone="danger" size="sm">
            {impact.headEvalErrors} eval {plural(impact.headEvalErrors, "error")}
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

      {hasLockDiffs && <LockDiffCards diffs={impact.lockDiffs} />}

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
              </li>
            ))}
          </ul>
        </div>
      )}

      {impact.evalCost && <EvalCostView cost={impact.evalCost} />}

      {!hasLockDiffs && !hasOutputChanges && impact.headEvalErrors === 0 && (
        <p className="text-caption text-muted-foreground">
          {changes !== null
            ? "No lockfile or evaluated output changes against trunk."
            : impact.evaluating
              ? "No lockfile changes against trunk. The outputs show once this revision is evaluated."
              : "No lockfile changes against trunk. The Nix outputs page shows the evaluation of this revision."}
        </p>
      )}
    </Card>
  );
}
