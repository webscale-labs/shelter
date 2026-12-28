import type { FlakeChange } from "$/ci_manifest";
import { ClosureDiffView } from "@/components/ci/closure-diff";
import { DrvDiffView } from "@/components/ci/drv-diff";
import { Badge } from "@/components/ui/badge";
import { outputPath } from "@/lib/flake";

const TONES = { added: "success", modified: "warning", removed: "danger" } as const;

/** The outputs that a commit changed, each with how its closure and its derivation differ. */
export function OutputChanges({ changes }: { changes: FlakeChange[] }) {
  return (
    <ul className="flex flex-col gap-1.5 font-mono">
      {changes.map((change) => (
        <li key={`${change.change}/${outputPath(change)}`} className="flex flex-col gap-1">
          <span>
            <Badge tone={TONES[change.change]} size="sm">
              {change.change}
            </Badge>{" "}
            {outputPath(change)}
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
  );
}
