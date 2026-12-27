import type { CommitEffects } from "$/ci_effects";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { plural } from "@/lib/format";

/** The effects of commits by commit ID, as `commitEffects` gives them for a page. */
export type EffectsByCommit = ReadonlyMap<string, CommitEffects>;

export function effectsByCommit(effects: CommitEffects[]): EffectsByCommit {
  return new Map(effects.map((commit) => [commit.commitId, commit]));
}

const STATUS = {
  running: { label: "Effects running", tone: "warning" },
  queued: { label: "Effects queued", tone: "neutral" },
  failed: { label: "Effects failed", tone: "danger" },
  passed: { label: "Effects passed", tone: "success" },
  superseded: { label: "Effects superseded", tone: "outline" },
} as const;

/** How the effects of a commit went, or nothing for a commit without any. */
export function EffectBadge({ effects }: { effects: CommitEffects | undefined }) {
  if (!effects) return null;
  const { label, tone } = STATUS[effects.status as keyof typeof STATUS];
  return (
    <Badge tone={tone} size="sm" className="shrink-0" title={`${effects.effects} ${plural(effects.effects, "effect")}`}>
      {effects.status === "running" && <BadgeDot pulse />}
      {label}
    </Badge>
  );
}
