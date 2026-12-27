import type { LockFileDiff, LockInputDiff } from "$/lock_diff";
import { Badge } from "@/components/ui/badge";
import { Card } from "@/components/ui/card";
import { shortId } from "@/lib/format";

const changeTone = {
  added: "success",
  updated: "warning",
  removed: "danger",
} as const;

function formatAgeDelta(oldSecs: number | null, newSecs: number | null): string | null {
  if (oldSecs === null || newSecs === null) return null;
  const delta = newSecs - oldSecs;
  if (delta === 0) return null;
  const sign = delta > 0 ? "+" : "-";
  const abs = Math.abs(delta);
  if (abs < 3600) return `${sign}${Math.max(1, Math.round(abs / 60))}m`;
  if (abs < 86400) return `${sign}${Math.round(abs / 3600)}h`;
  return `${sign}${Math.round(abs / 86400)}d`;
}

/**
 * Human-readable summary of Nix `flake.lock` and Tack `.tack/pins.lock.json` input changes,
 * rendered above raw JSON diffs so reviewers see exact revision bumps, compare links, and hash
 * warnings at a glance.
 */
export function LockDiffCards({ diffs }: { diffs: LockFileDiff[] }) {
  if (diffs.length === 0) return null;
  return (
    <div className="flex min-w-0 flex-col gap-2.5">
      {diffs.map((diff) => (
        <Card key={diff.path} className="min-w-0 gap-2 p-3">
          <div className="flex min-w-0 flex-wrap items-center gap-2 text-caption">
            <span className="font-mono font-bold text-foreground">{diff.path}</span>
            <Badge tone="outline" size="sm">
              {diff.kind === "tack" ? "Tack lock" : "Flake lock"}
            </Badge>
            {diff.added > 0 && (
              <Badge tone="success" size="sm">
                +{diff.added} added
              </Badge>
            )}
            {diff.updated > 0 && (
              <Badge tone="warning" size="sm">
                ~{diff.updated} updated
              </Badge>
            )}
            {diff.removed > 0 && (
              <Badge tone="danger" size="sm">
                -{diff.removed} removed
              </Badge>
            )}
          </div>
          {diff.unreadable !== null ? (
            <p className="text-caption text-destructive">The input changes can't be shown. {diff.unreadable}</p>
          ) : (
            <ul className="divide-y divide-border rounded-md border bg-card-muted">
              {diff.entries.map((entry) => (
                <LockDiffRow key={entry.name} entry={entry} />
              ))}
            </ul>
          )}
        </Card>
      ))}
    </div>
  );
}

const SIGNER_NOTE = "Shelter does not verify signatures of lock files.";

/** The signer that a lock file names. Its author can write any name there, so this is no proof. */
export function ClaimedSigner({ name }: { name: string }) {
  return (
    <Badge tone="outline" size="sm" className="max-w-full" title={`The lock file claims the signer ${name}. ${SIGNER_NOTE}`}>
      <span className="truncate">claims signer {name}</span>
    </Badge>
  );
}

function LockDiffRow({ entry }: { entry: LockInputDiff }) {
  const delta = formatAgeDelta(entry.oldModified, entry.newModified);
  const external = entry.compareUrl?.startsWith("http") ?? false;
  return (
    <li className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 px-2.5 py-1.5 text-caption">
      <Badge tone={changeTone[entry.kind]} size="sm">
        {entry.kind}
      </Badge>
      <span className="font-mono font-bold text-foreground">{entry.name}</span>
      {entry.group && (
        <Badge tone="outline" size="sm">
          {entry.group}
        </Badge>
      )}
      <span className="truncate font-mono text-muted-foreground" title={entry.sourceLabel}>
        {entry.sourceLabel}
      </span>
      {entry.sameRevHashChanged && (
        <Badge tone="danger" size="sm" title="The commit revision did not change, but narHash changed">
          narHash changed
        </Badge>
      )}
      {entry.hostChanged && (
        <Badge tone="danger" size="sm" className="h-auto max-w-full wrap-anywhere whitespace-normal">
          host changed: {entry.oldHost ?? "none"} → {entry.newHost ?? "none"}
        </Badge>
      )}
      {entry.kind === "updated" && (entry.signerChange === "removed" || entry.signerChange === "updated") && (
        <Badge
          tone="danger"
          size="sm"
          title={`The lock file claimed the signer ${entry.oldClaimedSigner} before. ${SIGNER_NOTE}`}
        >
          {entry.signerChange === "removed" ? "signature removed" : "claimed signer changed"}
        </Badge>
      )}
      {entry.newClaimedSigner && <ClaimedSigner name={entry.newClaimedSigner} />}
      <div className="flex-1" />
      <span className="flex shrink-0 items-center gap-1.5 font-mono">
        {entry.kind === "updated" && entry.oldRev && entry.newRev && entry.oldRev !== entry.newRev ? (
          entry.compareUrl ? (
            <a
              href={entry.compareUrl}
              target={external ? "_blank" : undefined}
              rel={external ? "noreferrer" : undefined}
              className="text-accent hover:underline"
              title={`Compare ${entry.oldRev}..${entry.newRev}`}
            >
              {shortId(entry.oldRev)} → {shortId(entry.newRev)}
            </a>
          ) : (
            <span className="text-foreground">
              {shortId(entry.oldRev)} → {shortId(entry.newRev)}
            </span>
          )
        ) : entry.newRev ? (
          <span className="text-foreground">{shortId(entry.newRev)}</span>
        ) : entry.oldRev ? (
          <span className="text-muted-foreground line-through">{shortId(entry.oldRev)}</span>
        ) : null}
        {delta && <span className="text-muted-foreground">({delta})</span>}
      </span>
      {entry.detail && (
        <span className="w-full font-mono text-[11px]/[16px] text-muted-foreground">{entry.detail}</span>
      )}
    </li>
  );
}
