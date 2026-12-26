"use client";

import * as React from "react";
import { type ProposalNixImpact as NixImpactData, proposalNixImpact } from "$/ci_automation";
import { ClosureDiffView } from "@/components/ci/closure-diff";
import { DrvDiffView } from "@/components/ci/drv-diff";
import { LockDiffCards } from "@/components/ci/lock-diff";
import { Badge } from "@/components/ui/badge";
import { Card } from "@/components/ui/card";
import { ACCENT_LINK } from "@/components/text-links";
import { plural } from "@/lib/format";
import { commitRev, projectHref } from "@/lib/project-route";

const changeTones = { added: "success", modified: "warning", removed: "danger" } as const;

/**
 * Summarizes the Nix impact of a proposal tip against trunk(): lockfile input diffs, evaluated
 * output changes, per-output eval errors, and runtime closure deltas.
 */
export function ProposalNixImpact({ path, commit }: { path: string; commit: string }) {
  const [impact, setImpact] = React.useState<NixImpactData | null>(null);

  React.useEffect(() => {
    let active = true;
    proposalNixImpact(path, commit).then(
      (data) => {
        if (active) setImpact(data);
      },
      () => {},
    );
    return () => {
      active = false;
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

      {!hasLockDiffs && !hasOutputChanges && impact.headEvalErrors === 0 && (
        <p className="text-caption text-muted-foreground">
          {changes === null
            ? "No lockfile changes against trunk. Visit the Nix outputs page to evaluate this revision."
            : "No lockfile or evaluated output changes against trunk."}
        </p>
      )}
    </Card>
  );
}
