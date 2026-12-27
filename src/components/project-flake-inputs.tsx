"use client";

import * as React from "react";
import type { FlakeLock, LockNode, NixInput } from "$/flake";
import { type FollowsCleanupResult, openFollowsCleanupProposal } from "$/nix_ecosystem";
import { errorMessage } from "@/components/problem";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import {
  type DuplicateFlakeInput,
  type FlakeInput,
  type InputTreeEdge,
  duplicateFlakeInputs,
  flakeInputTree,
  flakeInputs,
  refLabel,
  upstreamRefUrls,
} from "@/lib/flake";
import { plural, shortId } from "@/lib/format";
import { proposalHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

/**
 * Interactive Flake Inputs sidebar card: flat list or transitive Input Tree view, clickable
 * upstream repo & commit links, and static duplicate-input bloat detection with copyable `follows`
 * / Tack `[all_follow]` suggestions and one-click `follows` cleanup proposals.
 */
export function FlakeInputsCard({
  path,
  declared,
  lock,
  title,
}: {
  path?: string;
  declared: NixInput[];
  lock: FlakeLock | null;
  title: string;
}) {
  const inputs = React.useMemo(() => flakeInputs(declared, lock), [declared, lock]);
  const tree = React.useMemo(() => flakeInputTree(lock), [lock]);
  const duplicates = React.useMemo(() => duplicateFlakeInputs(lock), [lock]);
  const hasTransitive = React.useMemo(
    () => tree.some((edge) => edge.children.length > 0 || edge.followsPath !== null),
    [tree],
  );
  const [view, setView] = React.useState<"list" | "tree">("list");

  return (
    <Card className="min-w-0 gap-2.5">
      <div className="flex items-center gap-1.5">
        <h2 className="text-label font-bold text-foreground">{title}</h2>
        <span className="text-caption text-muted-foreground">({inputs.length})</span>
        <div className="flex-1" />
        {hasTransitive && (
          <div className="inline-flex rounded-md border border-border bg-card-muted p-0.5 text-[11px]/[14px]">
            <button
              type="button"
              onClick={() => setView("list")}
              className={cn(
                "rounded px-1.5 py-0.5 font-medium",
                view === "list" ? "bg-background text-foreground shadow-xs" : "text-muted-foreground hover:text-foreground",
              )}
            >
              List
            </button>
            <button
              type="button"
              onClick={() => setView("tree")}
              className={cn(
                "rounded px-1.5 py-0.5 font-medium",
                view === "tree" ? "bg-background text-foreground shadow-xs" : "text-muted-foreground hover:text-foreground",
              )}
            >
              Tree
            </button>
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
  const date = modifiedDate(resolved?.locked?.lastModified ?? null);
  const { repoUrl, revUrl } = upstreamRefUrls(resolved?.locked);
  const rev = resolved?.locked?.rev ?? null;
  const sourceText = sourceLabel(declared, resolved);

  return (
    <div className="flex min-w-0 items-center gap-1.5">
      <div className="flex min-w-0 flex-col gap-px text-caption leading-4">
        <span className="flex flex-wrap items-center gap-1 font-mono font-bold text-foreground">
          {repoUrl ? (
            <a href={repoUrl} target="_blank" rel="noreferrer" className="hover:underline">
              {name}
            </a>
          ) : (
            name
          )}
          {(declared?.flake?.boolean === false || resolved?.flake === false) && (
            <Badge tone="outline" size="sm" title="flake = false: its source is used as it is">
              not a flake
            </Badge>
          )}
          {input.locked?.follows && (
            <Badge tone="outline" size="sm" title={`follows ${input.locked.follows.join("/")}`}>
              follows
            </Badge>
          )}
        </span>
        <span className="truncate font-mono text-muted-foreground" title={sourceText}>
          {repoUrl ? (
            <a href={repoUrl} target="_blank" rel="noreferrer" className="hover:text-foreground hover:underline">
              {sourceText}
            </a>
          ) : (
            sourceText
          )}
          {rev && (
            <>
              {" @ "}
              {revUrl ? (
                <a href={revUrl} target="_blank" rel="noreferrer" className="hover:text-foreground hover:underline">
                  {shortId(rev)}
                </a>
              ) : (
                shortId(rev)
              )}
            </>
          )}
        </span>
      </div>
      <div className="flex-1" />
      {date && (
        <span className="shrink-0 text-caption text-muted-foreground">
          <Time value={date.toISOString()} />
        </span>
      )}
    </div>
  );
}

function TreeEdgeRow({ edge, depth }: { edge: InputTreeEdge; depth: number }) {
  const { repoUrl, revUrl } = upstreamRefUrls(edge.node?.locked);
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
              {revUrl ? (
                <a href={revUrl} target="_blank" rel="noreferrer" className="hover:text-foreground hover:underline">
                  {shortId(rev)}
                </a>
              ) : (
                shortId(rev)
              )}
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

function DuplicatesNotice({ path, duplicates }: { path?: string; duplicates: DuplicateFlakeInput[] }) {
  const [copiedKey, setCopiedKey] = React.useState<string | null>(null);
  const [opening, setOpening] = React.useState(false);
  const [proposal, setProposal] = React.useState<FollowsCleanupResult | null>(null);
  const [proposalErr, setProposalErr] = React.useState<string | null>(null);

  const canPropose = path !== undefined && duplicates.some((d) => d.rootName !== null);

  const handleOpenProposal = () => {
    if (!path) return;
    setOpening(true);
    setProposalErr(null);
    openFollowsCleanupProposal(path).then(
      (res) => {
        setProposal(res);
        setOpening(false);
      },
      (err: unknown) => {
        setProposalErr(errorMessage(err));
        setOpening(false);
      },
    );
  };

  return (
    <details className="rounded-md border border-warning/40 bg-card-muted px-2.5 py-2 text-caption">
      <summary className="cursor-pointer font-medium text-foreground">
        <Badge tone="warning" size="sm" className="me-1.5">
          {duplicates.length} duplicated
        </Badge>
        {duplicates
          .slice(0, 2)
          .map((d) => `${d.copies.length}× ${d.rootName ?? d.canonical.split("/").at(-1)}`)
          .join(", ")}
      </summary>
      {canPropose && (
        <div className="mt-2 flex flex-col gap-1.5 border-b border-border pb-2">
          <Button
            type="button"
            size="sm"
            variant="secondary"
            disabled={opening}
            onClick={handleOpenProposal}
            className="self-start"
          >
            {opening ? "Opening proposal…" : "Open follows cleanup proposal"}
          </Button>
          {proposal && path && (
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
          {proposalErr && <p className="text-[11px] text-danger">{proposalErr}</p>}
        </div>
      )}
      <ul className="mt-2 flex flex-col gap-2">
        {duplicates.map((dup) => {
          const target = dup.rootName ?? dup.canonical.split("/").at(-1) ?? "nixpkgs";
          const nonRootReferrers = dup.copies
            .flatMap((c) => c.referrers)
            .filter((r) => r.includes("."));
          const followsSnippet =
            nonRootReferrers.length > 0
              ? nonRootReferrers
                  .map((r) => {
                    const [parent, child] = r.split(".");
                    return `inputs.${parent}.inputs.${child}.follows = "${target}";`;
                  })
                  .join("\n")
              : `[all_follow]\n${target} = ["${target}"]`;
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
              <button
                type="button"
                onClick={() => {
                  void navigator.clipboard.writeText(followsSnippet).then(() => {
                    setCopiedKey(dup.canonical);
                    window.setTimeout(() => setCopiedKey(null), 1600);
                  });
                }}
                className="self-start font-mono text-[11px] text-accent hover:underline"
              >
                {copiedKey === dup.canonical ? "Copied follows suggestion ✓" : "Copy follows fix"}
              </button>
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

function modifiedDate(lastModified: number | null): Date | null {
  if (lastModified === null || lastModified < 0) return null;
  const date = new Date(lastModified * 1000);
  return Number.isNaN(date.getTime()) ? null : date;
}
