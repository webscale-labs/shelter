import type { DrvDiff } from "$/nix_drv_diff";
import { Badge } from "@/components/ui/badge";
import { plural } from "@/lib/format";

const toneFor = {
  added: "success",
  changed: "warning",
  removed: "danger",
} as const;

/**
 * Compact structural `.drv` diff viewer (`nix-diff` in the browser), leading with the change that
 * caused the rebuild when one is known ("Rebuilt because Cargo.lock changed →
 * vendor-cargo-deps.drv → app.drv") and collapsing the full derivation details underneath.
 */
export function DrvDiffView({ diff }: { diff: DrvDiff }) {
  const total =
    diff.envChanges.length +
    diff.inputDrvChanges.length +
    diff.addedSrcs.length +
    diff.removedSrcs.length +
    (diff.builderChanged ? 1 : 0) +
    (diff.argsChanged ? 1 : 0);
  if (total === 0 && diff.causalChain.length === 0) return null;

  return (
    <details className="rounded-md border bg-card-muted px-2.5 py-1.5 text-caption">
      <summary className="cursor-pointer font-sans text-muted-foreground hover:text-foreground">
        {diff.causalChain.length > 0 ? (
          <span className="inline-flex flex-wrap items-center gap-1 align-middle">
            <span>Rebuilt because</span>
            {diff.causalChain.map((hop, idx) => (
              <span key={`${idx}:${hop}`} className="inline-flex items-center gap-1">
                {idx > 0 && <span className="text-muted-foreground">→</span>}
                <code className="rounded bg-background/80 px-1 py-0.5 font-mono text-[11px] text-foreground">
                  {hop}
                </code>
              </span>
            ))}
            {total > 0 && (
              <span className="text-muted-foreground">
                ({total} {plural(total, "change")})
              </span>
            )}
          </span>
        ) : (
          <span>
            Why rebuilt ({total} derivation {plural(total, "change")})
          </span>
        )}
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
