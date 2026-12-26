"use client";

import type { ClosureChangeKind, ClosureDiff, ClosurePackageDiff } from "$/nix_diff";
import { LiningFigures } from "@/components/lining-figures";
import { Badge } from "@/components/ui/badge";
import { Collapsible, CollapsibleChevron, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import { formatSize } from "@/lib/format";
import { cn } from "@/lib/utils";

function formatSignedSize(bytes: number): string {
  if (bytes === 0) return "±0 B";
  const sign = bytes > 0 ? "+" : "−";
  return `${sign}${formatSize(Math.abs(bytes))}`;
}

function badgeTone(delta: number): "warning" | "success" | "neutral" {
  if (delta > 0) return "warning";
  if (delta < 0) return "success";
  return "neutral";
}

const kindMeta: Record<ClosureChangeKind, { symbol: string; tone: string; label: string }> = {
  added: { symbol: "+", tone: "text-success", label: "Added" },
  removed: { symbol: "−", tone: "text-destructive", label: "Removed" },
  upgraded: { symbol: "↑", tone: "text-success", label: "Upgraded" },
  downgraded: { symbol: "↓", tone: "text-warning", label: "Downgraded" },
  changed: { symbol: "~", tone: "text-foreground", label: "Changed" },
  rebuilt: { symbol: "↻", tone: "text-muted-foreground", label: "Rebuilt" },
};

/**
 * Compact expandable `dix`-style closure diff showing runtime size delta, path count delta,
 * and added / removed / upgraded / downgraded / rebuilt packages.
 */
export function ClosureDiffView({
  diff,
  label,
}: {
  diff: ClosureDiff;
  label?: string;
}) {
  const rows: ClosurePackageDiff[] = [...diff.changed, ...diff.added, ...diff.removed];
  const hasRows = rows.length > 0;
  const counts = [
    diff.totalAdded > 0 ? `+${diff.totalAdded}` : null,
    diff.totalRemoved > 0 ? `−${diff.totalRemoved}` : null,
    diff.totalChanged > 0 ? `~${diff.totalChanged}` : null,
  ].filter(Boolean);

  if (!hasRows && diff.sizeDelta === 0) {
    return (
      <span className="text-caption text-muted-foreground">
        Closure unchanged ({formatSize(diff.sizeAfter)})
      </span>
    );
  }

  return (
    <Collapsible className="min-w-0">
      <CollapsibleTrigger className="focus-ring inline-flex max-w-full flex-wrap items-center gap-1.5 rounded-sm py-0.5 text-start text-caption outline-transparent hover:text-foreground focus-visible:outline-ring">
        <CollapsibleChevron />
        {label && <span className="font-mono font-semibold text-foreground">{label}</span>}
        <Badge size="sm" tone={badgeTone(diff.sizeDelta)}>
          <LiningFigures>{formatSignedSize(diff.sizeDelta)}</LiningFigures>
        </Badge>
        <span className="text-muted-foreground">
          <LiningFigures>{`${formatSize(diff.sizeBefore)} → ${formatSize(diff.sizeAfter)}`}</LiningFigures>
        </span>
        {counts.length > 0 && (
          <span className="font-mono text-muted-foreground">({counts.join(" / ")})</span>
        )}
      </CollapsibleTrigger>
      <CollapsibleContent>
        <div className="mt-1.5 overflow-x-auto rounded-md border bg-card-muted">
          <table className="w-full text-left font-mono text-[12px]/[18px]">
            <tbody className="divide-y divide-border">
              {rows.map((item) => {
                const meta = kindMeta[item.kind];
                const versionText = formatVersions(item);
                return (
                  <tr key={`${item.kind}:${item.name}`}>
                    <td className={cn("w-6 px-2 py-1 text-center font-bold", meta.tone)} title={meta.label}>
                      {meta.symbol}
                    </td>
                    <td className="px-2 py-1 font-semibold text-foreground">{item.name}</td>
                    <td className="px-2 py-1 text-muted-foreground">{versionText}</td>
                    <td
                      className={cn(
                        "px-2 py-1 text-end whitespace-nowrap",
                        item.sizeDelta > 0
                          ? "text-warning"
                          : item.sizeDelta < 0
                            ? "text-success"
                            : "text-muted-foreground",
                      )}
                    >
                      <LiningFigures>{formatSignedSize(item.sizeDelta)}</LiningFigures>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      </CollapsibleContent>
    </Collapsible>
  );
}

function formatVersions(item: ClosurePackageDiff): string {
  const from = item.fromVersions.join(", ");
  const to = item.toVersions.join(", ");
  if (item.kind === "added") return to || "—";
  if (item.kind === "removed") return from || "—";
  if (item.kind === "rebuilt") return to || from || "rebuilt";
  if (from && to) return `${from} → ${to}`;
  return to || from || "—";
}
