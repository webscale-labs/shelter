"use client";

import * as React from "react";
import type { FlakeLock, LockNode, NixInput } from "$/flake";
import { type FollowsCleanupResult, openFollowsCleanupProposal } from "$/nix_ecosystem";
import { InputRow, UpstreamLink } from "@/components/flake-input-row";
import { useTask } from "@/components/requests";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { CopyTextButton } from "@/components/ui/copy-button";
import {
  type DuplicateFlakeInput,
  type FlakeInput,
  type InputTreeEdge,
  duplicateFlakeInputs,
  flakeInputTree,
  flakeInputs,
  followsFix,
  otherHost,
  refLabel,
  upstreamUrls,
} from "@/lib/flake";
import { plural, shortId } from "@/lib/format";
import { proposalHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

/**
 * The inputs of the flake as a list or, with those of its inputs, as a tree, and the ones that
 * flake.lock has more than once, with `follows` lines to copy and a proposal that adds them.
 */
export function FlakeInputsCard({
  path,
  declared,
  lock,
  title,
}: {
  path: string;
  declared: NixInput[];
  lock: FlakeLock | null;
  title: string;
}) {
  const inputs = React.useMemo(() => flakeInputs(declared, lock), [declared, lock]);
  const tree = React.useMemo(() => flakeInputTree(lock), [lock]);
  const duplicates = React.useMemo(() => duplicateFlakeInputs(lock), [lock]);
  const hasTransitive = tree.some((edge) => edge.children.length > 0 || edge.followsPath !== null);
  const [view, setView] = React.useState<"list" | "tree">("list");

  return (
    <Card className="min-w-0 gap-2.5">
      <div className="flex items-center gap-1.5">
        <h2 className="text-label font-bold text-foreground">{title}</h2>
        <span className="text-caption text-muted-foreground">({inputs.length})</span>
        <div className="flex-1" />
        {hasTransitive && (
          <div className="inline-flex rounded-md border border-border bg-card-muted p-0.5 text-[11px]/[14px]">
            {([["list", "List"], ["tree", "Tree"]] as const).map(([value, label]) => (
              <button
                key={value}
                type="button"
                aria-pressed={view === value}
                onClick={() => setView(value)}
                className={cn(
                  "rounded px-1.5 py-0.5 font-medium",
                  view === value ? "bg-background text-foreground shadow-xs" : "text-muted-foreground hover:text-foreground",
                )}
              >
                {label}
              </button>
            ))}
          </div>
        )}
      </div>

      {duplicates.length > 0 && <DuplicatesNotice path={path} duplicates={duplicates} />}

      {inputs.length === 0 ? (
        <p className="text-caption text-muted-foreground">The flake declares no inputs.</p>
      ) : view === "tree" ? (
        <ul className="flex min-w-0 flex-col gap-1.5">
          {tree.map((edge) => (
            <TreeEdgeRow key={`${edge.name}:${edge.targetKey ?? "none"}`} edge={edge} depth={0} />
          ))}
        </ul>
      ) : (
        <div className="flex min-w-0 flex-col gap-2">
          {inputs.map((input) => (
            <FlakeInputRow key={input.name} input={input} />
          ))}
        </div>
      )}
    </Card>
  );
}

function FlakeInputRow({ input }: { input: FlakeInput }) {
  const { name, declared, node, followed } = input;
  const resolved = node ?? followed;
  const locked = resolved?.locked;
  const lockedHost = lockHost(resolved);
  const host = otherHost(locked?.kind ?? null, lockedHost);

  return (
    <InputRow
      name={name}
      source={sourceLabel(declared, resolved)}
      rev={locked?.rev ?? null}
      {...upstreamUrls(locked, lockedHost)}
      lastModified={locked?.lastModified ?? null}
      badges={
        <>
          {(declared?.flake?.boolean === false || resolved?.flake === false) && (
            <Badge tone="outline" size="sm" title="flake = false: its source is used as it is">
              not a flake
            </Badge>
          )}
          {host !== null && (
            <Badge tone="warning" size="sm" title={`flake.lock fetches this input from ${host}`}>
              {host}
            </Badge>
          )}
          {input.locked?.follows && (
            <Badge tone="outline" size="sm" title={`follows ${input.locked.follows.join("/")}`}>
              follows
            </Badge>
          )}
        </>
      }
    />
  );
}

function TreeEdgeRow({ edge, depth }: { edge: InputTreeEdge; depth: number }) {
  const { repoUrl, revUrl } = upstreamUrls(edge.node?.locked, lockHost(edge.node));
  const rev = edge.node?.locked?.rev ?? null;
  return (
    <li className="flex min-w-0 flex-col gap-1" style={depth > 0 ? { paddingLeft: 12 } : undefined}>
      <div className="flex min-w-0 items-baseline gap-1.5 font-mono text-caption">
        {depth > 0 && <span className="text-muted-foreground">└</span>}
        {repoUrl ? (
          <a href={repoUrl} target="_blank" rel="noreferrer" className="truncate font-bold text-foreground hover:underline">
            {edge.name}
          </a>
        ) : (
          <span className="truncate font-bold text-foreground">{edge.name}</span>
        )}
        {edge.followsPath !== null ? (
          <span className="truncate text-[11px] text-muted-foreground">
            → {edge.followsPath.join("/") || "root"}
          </span>
        ) : (
          rev && (
            <span className="shrink-0 text-[11px] text-muted-foreground">
              <UpstreamLink href={revUrl}>{shortId(rev)}</UpstreamLink>
            </span>
          )
        )}
      </div>
      {edge.children.length > 0 && (
        <ul className="flex min-w-0 flex-col gap-1 border-l border-border pl-1">
          {edge.children.map((child) => (
            <TreeEdgeRow
              key={`${edge.name}/${child.name}:${child.targetKey ?? "none"}`}
              edge={child}
              depth={depth + 1}
            />
          ))}
        </ul>
      )}
    </li>
  );
}

function DuplicatesNotice({ path, duplicates }: { path: string; duplicates: DuplicateFlakeInput[] }) {
  const { busy, error, run } = useTask();
  const [proposal, setProposal] = React.useState<FollowsCleanupResult | null>(null);
  const canPropose = duplicates.some((d) => d.own.length > 0 && followsFix(d) !== "");

  return (
    <details className="rounded-md border border-warning/40 bg-card-muted px-2.5 py-2 text-caption">
      <summary className="cursor-pointer font-medium text-foreground">
        <Badge tone="warning" size="sm" className="me-1.5">
          {duplicates.length} duplicated
        </Badge>
        {duplicates
          .slice(0, 2)
          .map((d) => `${d.copies.length}× ${d.own[0]?.name ?? d.canonical.split("/").at(-1)}`)
          .join(", ")}
      </summary>
      {canPropose && (
        <div className="mt-2 flex flex-col gap-1.5 border-b border-border pb-2">
          <Button
            type="button"
            size="sm"
            variant="secondary"
            disabled={busy}
            onClick={() => void run(async () => setProposal(await openFollowsCleanupProposal(path)))}
            className="self-start"
          >
            {busy ? "Opening proposal…" : "Open follows cleanup proposal"}
          </Button>
          {proposal && (
            <p className="text-[11px] text-success">
              {proposal.summary}{" "}
              <a
                href={proposalHref(path, proposal.proposalNumber)}
                className="font-mono font-semibold underline"
              >
                View #{proposal.proposalNumber} →
              </a>
            </p>
          )}
          {error && <p className="text-[11px] text-destructive">{error}</p>}
        </div>
      )}
      <ul className="mt-2 flex flex-col gap-2">
        {duplicates.map((dup) => {
          const followsSnippet = followsFix(dup);
          return (
            <li key={dup.canonical} className="flex flex-col gap-1 border-t border-border pt-1.5 first:border-t-0 first:pt-0">
              <div className="flex items-center justify-between gap-2">
                <span className="truncate font-mono font-semibold text-foreground" title={dup.canonical}>
                  {dup.canonical}
                </span>
                <span className="shrink-0 font-mono text-[11px] text-muted-foreground">
                  {dup.copies.length} nodes · {dup.distinctRevs} {plural(dup.distinctRevs, "rev")}
                </span>
              </div>
              <div className="flex flex-wrap gap-1 font-mono text-[11px] text-muted-foreground">
                {dup.copies.map((copy) => (
                  <span key={copy.nodeKey} className="rounded bg-card px-1 py-0.5">
                    {copy.referrers[0] ?? copy.nodeKey}
                    {copy.rev ? `@${shortId(copy.rev)}` : ""}
                  </span>
                ))}
              </div>
              {followsSnippet && (
                <CopyTextButton
                  value={followsSnippet}
                  copiedLabel="Copied follows suggestion ✓"
                  className="self-start font-mono text-[11px] text-accent hover:underline"
                >
                  Copy follows fix
                </CopyTextButton>
              )}
            </li>
          );
        })}
      </ul>
    </details>
  );
}

function sourceLabel(declared: NixInput | undefined, node: LockNode | undefined): string {
  if (declared?.url?.string != null) return declared.url.string;
  if (node?.locked) return refLabel(node.locked);
  if (node?.original) return refLabel(node.original);
  return "—";
}

/** The host that the lock entry of `node` names, if it isn't the usual one of its kind. */
function lockHost(node: LockNode | null | undefined): string | undefined {
  return node?.locked?.attrs.find((attr) => attr.name === "host")?.value;
}
