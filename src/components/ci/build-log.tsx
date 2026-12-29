"use client";

import * as React from "react";
import type { BuildGraph, BuildNode, BuildPhase } from "$/ci_graph";
import { NixosTests } from "@/components/ci/nixos-tests";
import { LiningFigures } from "@/components/lining-figures";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Collapsible, CollapsibleChevron, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { formatSeconds, plural } from "@/lib/format";
import { codeHref, commitRev, resolveRepoPath } from "@/lib/project-route";
import { isPending, isSettled } from "@/lib/sandbox-status";
import { cn } from "@/lib/utils";

const caption = "text-caption text-muted-foreground";
const rawLogClass =
  "max-h-96 overflow-auto rounded-md border bg-card-muted px-3 py-2 font-mono text-[13px]/[20px] whitespace-pre-wrap break-words";

/** Matches `/nix/store/<32-char>-<name>.drv` or relative `path/to/file.ext:123(:45)` locations. */
const LOG_TOKEN_RE =
  /(\/nix\/store\/[0-9a-z]{32}-[A-Za-z0-9+._?=-]{1,180}\.drv)|((?<![A-Za-z0-9_./:-])(?:[A-Za-z0-9_.-]+\/)*[A-Za-z0-9_.-]+\.(?:rs|ts|tsx|js|jsx|mjs|cjs|nix|py|go|c|cc|cpp|h|hpp|zig|sh|toml|json|md|java|cs|rb|lua|ex|exs):([1-9][0-9]{0,6})(?::[0-9]{1,5})?)/g;

/** What a log links to: the places it names in the code of `commit`, and the steps of its derivations. */
type LogLinks = {
  projectPath?: string;
  commit?: string;
  drvIds: ReadonlySet<string>;
  onJumpDrv: (drvPath: string) => void;
};

/** A build that Nix fetched instead of running it. */
function isCached(node: BuildNode): boolean {
  return node.kind === "substitute" || node.kind === "copy_path";
}

/**
 * The log of a Nix build, as steps per derivation with their phases, as a timeline, and as text, below the
 * subtests of its NixOS tests. Without a `graph` the text has no tabs. With `projectPath` and `commit`, the
 * files it names are links.
 */
export function BuildLog({ graph, log, status, downloadName, projectPath, commit }: {
  graph: BuildGraph | null;
  log: string;
  /** That of the job, as in `SANDBOX_STATUS`. */
  status: string;
  downloadName: string;
  projectPath?: string;
  commit?: string;
}) {
  const running = isPending(status);
  const settled = isSettled(status);
  const [hideSubstituted, setHideSubstituted] = React.useState(false);
  const [tab, setTab] = React.useState("steps");
  const [focusedDrv, setFocusedDrv] = React.useState<string | null>(null);

  const drvIds = React.useMemo(() => new Set(graph?.nodes.flatMap((node) => node.drvPath ?? [])), [graph]);
  const jumpToDrv = (drvPath: string) => {
    setHideSubstituted(false);
    setTab("steps");
    setFocusedDrv(drvPath);
  };
  const links: LogLinks = { projectPath, commit, drvIds, onJumpDrv: jumpToDrv };

  if (graph === null || (graph.nodes.length === 0 && graph.diagnostics.length === 0)) {
    return (
      <div className="grid min-w-0 gap-2.5">
        <NixosTests log={log} graph={graph} status={status} />
        <pre className={rawLogClass}>
          <LinkedLogText text={log} links={links} />
        </pre>
      </div>
    );
  }

  const { summary, nodes, diagnostics } = graph;
  const builtCount = Math.max(0, summary.succeeded - summary.substituted);
  const totalFinished = builtCount + summary.substituted;
  const cacheHitPct =
    summary.substituted > 0 && totalFinished > 0 ? Math.round((summary.substituted / totalFinished) * 100) : null;
  const hasBuilds = nodes.some((node) => node.kind === "build");
  const onlyWarnings = diagnostics.every((message) => message.startsWith("warning:"));
  const visibleNodes = hideSubstituted ? nodes.filter((node) => !isCached(node)) : nodes;
  const counts = [
    { count: summary.running, tone: "warning", label: "running" },
    { count: summary.failed, tone: "danger", label: "failed" },
    { count: builtCount, tone: settled ? "success" : "neutral", label: settled ? "built" : "done" },
    { count: summary.substituted, tone: "neutral", label: "substituted" },
  ] as const;

  const downloadLog = () => {
    const blob = new Blob([log], { type: "text/plain;charset=utf-8" });
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = downloadName;
    link.click();
    URL.revokeObjectURL(url);
  };

  return (
    <Tabs value={tab} onValueChange={setTab} className="min-w-0 gap-2.5">
      <div className="flex min-w-0 flex-wrap items-center gap-2">
        <div className="flex flex-wrap items-center gap-1.5">
          {counts.map(({ count, tone, label }) => count > 0 && (
            <Badge key={label} size="sm" tone={tone}>
              {label === "running" && <BadgeDot pulse />}
              <LiningFigures>{`${count} ${label}`}</LiningFigures>
            </Badge>
          ))}
          {cacheHitPct !== null && (
            <Badge
              size="sm"
              tone="outline"
              title={`${summary.substituted} of ${totalFinished} derivations came from cache`}
            >
              <LiningFigures>{`${cacheHitPct}% cache hit`}</LiningFigures>
            </Badge>
          )}
        </div>
        <div className="flex-1" />
        <div className="flex flex-wrap items-center gap-1.5">
          {summary.substituted > 0 && hasBuilds && (
            <Button
              type="button"
              size="sm"
              variant="ghost"
              onClick={() => setHideSubstituted((prev) => !prev)}
            >
              {hideSubstituted ? `Show cached (${summary.substituted})` : "Hide cached"}
            </Button>
          )}
          {log.length > 0 && (
            <Button type="button" size="sm" variant="ghost" onClick={downloadLog}>
              Download
            </Button>
          )}
          <TabsList variant="segmented">
            <TabsTrigger value="steps">Steps</TabsTrigger>
            <TabsTrigger value="timeline">Timeline</TabsTrigger>
            <TabsTrigger value="raw">Raw log</TabsTrigger>
          </TabsList>
        </div>
      </div>

      <NixosTests log={log} graph={graph} status={status} />

      <TabsContent value="steps" className="grid min-w-0 gap-2">
        {diagnostics.length > 0 && (
          <div
            className={cn(
              "min-w-0 rounded-md border px-3 py-2",
              onlyWarnings ? "bg-card-muted" : "border-destructive/40 bg-destructive/5",
            )}
          >
            <p className={cn("mb-1 text-caption font-semibold", onlyWarnings ? "text-foreground" : "text-destructive")}>
              Nix diagnostics ({diagnostics.length})
            </p>
            <pre className="max-h-48 overflow-auto font-mono text-[12px]/[18px] whitespace-pre-wrap break-words text-foreground">
              <LinkedLogText text={diagnostics.join("\n")} links={links} />
            </pre>
          </div>
        )}

        {visibleNodes.length > 0 ? (
          <ul className="min-w-0 divide-y divide-border rounded-md border">
            {visibleNodes.map((node) => (
              <BuildStepRow
                key={node.id}
                node={node}
                settled={settled}
                focused={focusedDrv !== null && node.drvPath === focusedDrv}
                links={links}
              />
            ))}
          </ul>
        ) : (
          <p className={caption}>
            {running ? "Waiting for build derivations…" : "No build steps to display."}
          </p>
        )}

        {summary.truncatedNodes && (
          <p className={caption}>
            Showing the first {nodes.length} of {summary.total} {plural(summary.total, "step")}.
          </p>
        )}
      </TabsContent>

      <TabsContent value="timeline" className="grid min-w-0 gap-2">
        <BuildWaterfall nodes={visibleNodes} settled={settled} onSelectDrv={jumpToDrv} />
      </TabsContent>

      <TabsContent value="raw">
        {log.length > 0 ? (
          <pre className={rawLogClass}>
            <LinkedLogText text={log} links={links} />
          </pre>
        ) : (
          <p className={caption}>{running ? "Waiting for output…" : "No raw log output."}</p>
        )}
      </TabsContent>
    </Tabs>
  );
}

/** A build that ended, before it is known whether it succeeded. */
const DONE_COLOR = "bg-foreground/50";

const LEGEND = [
  ["Local build", "bg-success"],
  ["Slowest or running", "bg-warning"],
  ["Failed", "bg-destructive"],
  ["Cached / copy", "bg-muted-foreground/40"],
] as const;

/** When each derivation ran, as a bar on a common time axis. */
function BuildWaterfall({ nodes, settled, onSelectDrv }: { nodes: BuildNode[]; settled: boolean; onSelectDrv: (drvPath: string) => void }) {
  if (nodes.length === 0) {
    return <p className={caption}>No build timeline entries to display.</p>;
  }
  const minStart = Math.min(...nodes.map((n) => n.startedMs));
  const maxEnd = Math.max(
    minStart + 1,
    ...nodes.map((n) => n.startedMs + Math.max(1, n.elapsedMs ?? 0)),
  );
  const totalSpan = Math.max(1, maxEnd - minStart);
  const longestLocalMs = Math.max(
    0,
    ...nodes.filter((n) => n.kind === "build").map((n) => n.elapsedMs ?? 0),
  );
  const barClass = (node: BuildNode, duration: number) => {
    if (node.status === "failed") return "bg-destructive";
    if (node.status === "running") return "bg-warning";
    if (isCached(node)) return "bg-muted-foreground/35";
    const slow = node.kind === "build" && longestLocalMs > 1000 && duration >= longestLocalMs * 0.75;
    return slow ? "bg-warning/90" : settled ? "bg-success/85" : DONE_COLOR;
  };

  return (
    <div className="flex min-w-0 flex-col gap-2 rounded-md border p-3">
      <div className="flex flex-wrap items-center justify-between gap-2 text-caption text-muted-foreground">
        <div className="flex flex-wrap items-center gap-3">
          {LEGEND.map(([label, color]) => (
            <span key={label} className="inline-flex items-center gap-1.5">
              <span className={cn("inline-block size-2.5 rounded-xs", color === "bg-success" && !settled ? DONE_COLOR : color)} />
              {label}
            </span>
          ))}
        </div>
        <span className="font-mono">
          Total span: <LiningFigures>{formatSeconds(totalSpan)}</LiningFigures>
        </span>
      </div>

      <ul className="flex min-w-0 flex-col gap-1.5">
        {nodes.map((node) => {
          const duration = Math.max(1, node.elapsedMs ?? 0);
          const leftPct = Math.min(99, Math.max(0, ((node.startedMs - minStart) / totalSpan) * 100));
          const widthPct = Math.max(1.2, Math.min(100 - leftPct, (duration / totalSpan) * 100));

          return (
            <li key={node.id} className="grid min-w-0 grid-cols-12 items-center gap-2 text-caption">
              <button
                type="button"
                disabled={!node.drvPath}
                onClick={() => node.drvPath && onSelectDrv(node.drvPath)}
                className={cn(
                  "col-span-4 truncate text-start font-mono",
                  node.drvPath ? "hover:text-accent hover:underline" : "cursor-default",
                  node.status === "failed"
                    ? "font-semibold text-destructive"
                    : isCached(node)
                      ? "text-muted-foreground"
                      : "text-foreground",
                )}
                title={node.drvPath ?? node.label}
              >
                {node.label}
              </button>
              <div className="relative col-span-6 h-4 overflow-hidden rounded-xs bg-card-muted">
                <div
                  className={cn("absolute top-0.5 bottom-0.5 rounded-xs", barClass(node, duration))}
                  style={{ left: `${leftPct}%`, width: `${widthPct}%` }}
                  title={`${node.label}: ${formatSeconds(duration)} (${node.kind})`}
                />
              </div>
              <span className="col-span-2 text-end font-mono text-[11px] text-muted-foreground">
                <LiningFigures>
                  {node.elapsedMs !== null ? formatSeconds(node.elapsedMs) : "…"}
                </LiningFigures>
              </span>
            </li>
          );
        })}
      </ul>
    </div>
  );
}

function LinkedLogText({ text, links: { projectPath, commit, drvIds, onJumpDrv } }: { text: string; links: LogLinks }) {
  if ((!projectPath || !commit) && drvIds.size === 0) return text;
  const parts: React.ReactNode[] = [];
  let lastIndex = 0;
  for (const match of text.matchAll(LOG_TOKEN_RE)) {
    if (match.index > lastIndex) {
      parts.push(text.slice(lastIndex, match.index));
    }
    const [full, drvPath, fileLoc, lineNum] = match;
    if (drvPath && drvIds.has(drvPath)) {
      parts.push(
        <button
          key={match.index}
          type="button"
          onClick={() => onJumpDrv(drvPath)}
          className="text-accent underline decoration-dotted hover:decoration-solid"
          title="Jump to derivation step"
        >
          {drvPath}
        </button>,
      );
    } else if (fileLoc && lineNum && projectPath && commit) {
      // Compilers print the segments of an include as they are written: `src/./main.c`.
      const cleanPath = resolveRepoPath("", fileLoc.slice(0, fileLoc.indexOf(":")));
      if (cleanPath !== null) {
        const href = `${codeHref(projectPath, commitRev(commit), cleanPath)}#L${lineNum}`;
        parts.push(
          <a key={match.index} href={href} className="text-accent hover:underline">
            {fileLoc}
          </a>,
        );
      } else {
        parts.push(full);
      }
    } else {
      parts.push(full);
    }
    lastIndex = match.index + full.length;
  }
  if (lastIndex < text.length) {
    parts.push(text.slice(lastIndex));
  }
  return parts;
}

/** One step. Until the job is `settled`, one that ended may have failed. */
function BuildStepRow({ node, settled, focused, links }: { node: BuildNode; settled: boolean; focused: boolean; links: LogLinks }) {
  const rowRef = React.useRef<HTMLLIElement | null>(null);
  React.useEffect(() => {
    if (focused) {
      rowRef.current?.scrollIntoView({ behavior: "smooth", block: "nearest" });
    }
  }, [focused]);

  const hasPhases = node.phases.length > 0;
  const hasLogs = hasPhases || node.logLines.length > 0 || node.logTruncated;
  const duration = node.elapsedMs !== null ? formatSeconds(node.elapsedMs) : null;
  const statusIcon =
    node.status === "failed" ? (
      <span className="font-bold text-destructive" aria-label="Failed">
        ✕
      </span>
    ) : node.status === "running" ? (
      <BadgeDot pulse className="bg-warning" />
    ) : isCached(node) ? (
      <span className="text-muted-foreground" aria-label="Substituted">
        ↓
      </span>
    ) : !settled ? (
      <span className="text-muted-foreground" role="img" aria-label="Done">
        •
      </span>
    ) : (
      <span className="font-bold text-success" aria-label="Succeeded">
        ✓
      </span>
    );

  const headerContent = (
    <>
      {hasLogs ? <CollapsibleChevron /> : <span className="inline-block size-4 shrink-0" />}
      <span className="inline-flex size-4 shrink-0 items-center justify-center text-caption">{statusIcon}</span>
      <span
        className={cn(
          "min-w-0 truncate font-mono text-caption",
          node.kind === "build" ? "font-semibold text-foreground" : "text-muted-foreground",
          node.status === "failed" && "text-destructive",
        )}
        title={node.drvPath ?? node.label}
      >
        {node.label}
      </span>
      {node.kind !== "build" && (
        <Badge size="sm" tone="outline" className="shrink-0 font-sans">
          {node.kind === "copy_path" ? "copy" : node.kind}
        </Badge>
      )}
      {node.phase && (
        <Badge size="sm" tone={node.status === "failed" ? "danger" : "neutral"} className="shrink-0 font-mono">
          {node.phase}
        </Badge>
      )}
      <span className="flex-1" />
      {duration && (
        <span className="shrink-0 font-mono text-caption text-muted-foreground">
          <LiningFigures>{duration}</LiningFigures>
        </span>
      )}
    </>
  );

  if (!hasLogs) {
    return (
      <li
        ref={rowRef}
        className={cn("flex min-w-0 items-center gap-2 px-3 py-1.5", focused && "bg-accent/10")}
      >
        {headerContent}
      </li>
    );
  }

  return (
    <li ref={rowRef} className={cn("min-w-0", focused && "bg-accent/10")}>
      <Collapsible defaultOpen={node.status === "failed" || focused}>
        <CollapsibleTrigger className="focus-ring flex w-full items-center gap-2 px-3 py-1.5 text-start outline-transparent hover:bg-secondary/50 focus-visible:outline-ring">
          {headerContent}
        </CollapsibleTrigger>
        <CollapsibleContent>
          <div className="border-t border-border bg-card-muted px-3 py-2">
            {hasPhases ? (
              <ul className="flex flex-col gap-1.5">
                {node.phases.map((phase, idx) => {
                  const isLast = idx === node.phases.length - 1;
                  return (
                    <BuildPhaseRow
                      key={`${idx}:${phase.name}`}
                      phase={phase}
                      failed={isLast && node.status === "failed"}
                      running={isLast && node.status === "running"}
                      done={isLast && !settled}
                      links={links}
                    />
                  );
                })}
              </ul>
            ) : (
              <>
                {node.logTruncated && (
                  <p className="mb-1 text-caption text-muted-foreground">Earlier lines truncated.</p>
                )}
                <pre className="max-h-72 overflow-auto font-mono text-[12px]/[18px] whitespace-pre-wrap break-words text-foreground">
                  <LinkedLogText text={node.logLines.join("\n")} links={links} />
                </pre>
              </>
            )}
          </div>
        </CollapsibleContent>
      </Collapsible>
    </li>
  );
}

/** One phase of a derivation, open when it is the one that failed or runs. */
function BuildPhaseRow({ phase, failed, running, done, links }: {
  phase: BuildPhase;
  failed: boolean;
  running: boolean;
  /** It ended, but maybe with a failure. */
  done: boolean;
  links: LogLinks;
}) {
  const hasLines = phase.logLines.length > 0 || phase.logTruncated;
  const duration = phase.elapsedMs !== null ? formatSeconds(phase.elapsedMs) : null;
  const header = (
    <>
      {hasLines ? <CollapsibleChevron /> : <span className="inline-block size-4 shrink-0" />}
      <span
        className={cn(
          "font-mono text-[12px] font-semibold",
          failed ? "text-destructive" : running ? "text-warning" : "text-foreground",
        )}
      >
        {phase.name}
      </span>
      <Badge size="sm" tone={failed ? "danger" : running ? "warning" : done ? "neutral" : "success"}>
        {failed ? "failed" : running ? "running" : done ? "done" : "ok"}
      </Badge>
      <span className="flex-1" />
      {duration && (
        <span className="font-mono text-[11px] text-muted-foreground">
          <LiningFigures>{duration}</LiningFigures>
        </span>
      )}
    </>
  );

  if (!hasLines) {
    return <li className="flex items-center gap-2 rounded border bg-background/60 px-2.5 py-1">{header}</li>;
  }

  return (
    <li className={cn("rounded border bg-background/60", failed && "border-destructive/40")}>
      <Collapsible defaultOpen={failed || running}>
        <CollapsibleTrigger className="focus-ring flex w-full items-center gap-2 px-2.5 py-1 text-start outline-transparent hover:bg-secondary/40 focus-visible:outline-ring">
          {header}
        </CollapsibleTrigger>
        <CollapsibleContent>
          <div className="border-t border-border px-2.5 py-1.5">
            {phase.logTruncated && (
              <p className="mb-1 text-[11px] text-muted-foreground">Earlier phase lines truncated.</p>
            )}
            <pre className="max-h-64 overflow-auto font-mono text-[12px]/[18px] whitespace-pre-wrap break-words text-foreground">
              <LinkedLogText text={phase.logLines.join("\n")} links={links} />
            </pre>
          </div>
        </CollapsibleContent>
      </Collapsible>
    </li>
  );
}
