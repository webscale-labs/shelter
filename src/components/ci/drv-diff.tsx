import type { DrvDiff } from "$/nix_drv_diff";
import { Badge } from "@/components/ui/badge";
import { plural } from "@/lib/format";

const toneFor = {
  added: "success",
  changed: "warning",
  removed: "danger",
} as const;

/**
 * Compact structural `.drv` diff viewer (`nix-diff` in the browser), explaining *why* a
 * derivation hash changed: env vars, input derivations, builder/args, or source paths.
 */
export function DrvDiffView({ diff }: { diff: DrvDiff }) {
  const total =
    diff.envChanges.length +
    diff.inputDrvChanges.length +
    diff.addedSrcs.length +
    diff.removedSrcs.length +
    (diff.builderChanged ? 1 : 0) +
    (diff.argsChanged ? 1 : 0);
  if (total === 0) return null;

  return (
    <details className="rounded-md border bg-card-muted px-2.5 py-1.5 text-caption">
      <summary className="cursor-pointer font-sans text-muted-foreground hover:text-foreground">
        Why rebuilt ({total} derivation {plural(total, "change")})
      </summary>
      <div className="mt-2 flex flex-col gap-2 font-mono text-[12px]/[18px]">
        {(diff.builderChanged || diff.argsChanged) && (
          <div className="flex flex-wrap gap-1.5">
            {diff.builderChanged && (
              <Badge tone="warning" size="sm">
                builder changed
              </Badge>
            )}
            {diff.argsChanged && (
              <Badge tone="warning" size="sm">
                args changed
              </Badge>
            )}
          </div>
        )}
        {diff.inputDrvChanges.length > 0 && (
          <div className="flex flex-col gap-1">
            <span className="font-sans text-[11px] font-semibold text-muted-foreground">Build inputs</span>
            <ul className="flex flex-col gap-0.5">
              {diff.inputDrvChanges.map((input) => (
                <li key={`${input.kind}:${input.name}`} className="flex flex-wrap items-center gap-1.5">
                  <Badge tone={toneFor[input.kind]} size="sm">
                    {input.kind}
                  </Badge>
                  <span className="font-semibold text-foreground">{input.name}</span>
                  {input.oldVersion || input.newVersion ? (
                    <span className="text-muted-foreground">
                      {input.oldVersion ?? "∅"} → {input.newVersion ?? "∅"}
                    </span>
                  ) : null}
                </li>
              ))}
            </ul>
          </div>
        )}
        {diff.envChanges.length > 0 && (
          <div className="flex flex-col gap-1">
            <span className="font-sans text-[11px] font-semibold text-muted-foreground">Environment</span>
            <ul className="flex flex-col gap-0.5">
              {diff.envChanges.map((env) => (
                <li key={`${env.kind}:${env.key}`} className="flex flex-wrap items-baseline gap-1.5">
                  <Badge tone={toneFor[env.kind]} size="sm">
                    {env.kind}
                  </Badge>
                  <span className="font-semibold text-foreground">{env.key}</span>
                  <span className="truncate text-muted-foreground">
                    {env.oldValue !== null ? JSON.stringify(env.oldValue) : "∅"} →{" "}
                    {env.newValue !== null ? JSON.stringify(env.newValue) : "∅"}
                  </span>
                </li>
              ))}
            </ul>
          </div>
        )}
        {(diff.addedSrcs.length > 0 || diff.removedSrcs.length > 0) && (
          <div className="font-sans text-[11px] text-muted-foreground">
            Sources: +{diff.addedSrcs.length} added, -{diff.removedSrcs.length} removed
          </div>
        )}
      </div>
    </details>
  );
}
