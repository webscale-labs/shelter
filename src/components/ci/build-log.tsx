"use client";

import * as React from "react";
import type { BuildGraph, BuildNode, BuildPhase } from "$/ci_graph";
import { LiningFigures } from "@/components/lining-figures";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Collapsible, CollapsibleChevron, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { formatSeconds, plural } from "@/lib/format";
import { codeHref, commitRev, resolveRepoPath } from "@/lib/project-route";
import { cn } from "@/lib/utils";

const caption = "text-caption text-muted-foreground";
const rawLogClass =
  "max-h-96 overflow-auto rounded-md border bg-card-muted px-3 py-2 font-mono text-[13px]/[20px] whitespace-pre-wrap break-words";

/** Matches `/nix/store/<32-char>-<name>.drv` or relative `path/to/file.ext:123(:45)` locations. */
const LOG_TOKEN_RE =
  /(\/nix\/store\/[0-9a-z]{32}-[A-Za-z0-9+._?=-]{1,180}\.drv)|((?<![A-Za-z0-9_./:-])(?:[A-Za-z0-9_.-]+\/)*[A-Za-z0-9_.-]+\.(?:rs|ts|tsx|js|jsx|mjs|cjs|nix|py|go|c|cc|cpp|h|hpp|zig|sh|toml|json|md|java|cs|rb|lua|ex|exs):([1-9][0-9]{0,6})(?::[0-9]{1,5})?)/g;

/**
 * Interactive Nix build log viewer backed by structured `@nix` internal-JSON events:
 * - **Steps**: per-derivation rows with collapsible stdenv phases (auto-expanding only the failing phase)
 * - **Timeline**: horizontal critical-path waterfall highlighting cache hits vs. slow local builds
 * - **Raw log**: linked plain-text stream with clickable `file:line` & `.drv` links
 */
export function BuildLog({
  graph,
  log,
  running = false,
  downloadName = "sandbox.log",
  projectPath,
  commit,
}: {
  graph: BuildGraph | null;
  log: string;
  running?: boolean;
  downloadName?: string;
  projectPath?: string;
  commit?: string;
}) {
  const [hideSubstituted, setHideSubstituted] = React.useState(false);
  const [tab, setTab] = React.useState("steps");
  const [focusedDrv, setFocusedDrv] = React.useState<string | null>(null);

  const drvIds = React.useMemo(() => {
    const set = new Set<string>();
    for (const node of graph?.nodes ?? []) {
      if (node.drvPath) set.add(node.drvPath);
    }
    return set;
  }, [graph]);

  const jumpToDrv = React.useCallback((drvPath: string) => {
    setHideSubstituted(false);
    setTab("steps");
    setFocusedDrv(drvPath);
  }, []);

  const hasGraph = graph !== null && (graph.nodes.length > 0 || graph.diagnostics.length > 0);
  if (!hasGraph) {
    return (
      <pre className={rawLogClass}>
        <LinkedLogText text={log} projectPath={projectPath} commit={commit} />
      </pre>
    );
  }

  const { summary, nodes, diagnostics } = graph;
  const builtCount = Math.max(0, summary.succeeded - summary.substituted);
  const totalFinished = builtCount + summary.substituted;
  const cacheHitPct =
    summary.substituted > 0 && totalFinished > 0 ? Math.round((summary.substituted / totalFinished) * 100) : null;
  const hasBuilds = nodes.some((node) => node.kind === "build");
  const onlyWarnings = diagnostics.every((message) => message.startsWith("warning:"));
  const visibleNodes = hideSubstituted
    ? nodes.filter((node) => node.kind !== "substitute" && node.kind !== "copy_path")
    : nodes;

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
          {summary.running > 0 && (
            <Badge size="sm" tone="warning">
              <BadgeDot pulse />
              <LiningFigures>{`${summary.running} running`}</LiningFigures>
            </Badge>
          )}
          {summary.failed > 0 && (
            <Badge size="sm" tone="danger">
              <LiningFigures>{`${summary.failed} failed`}</LiningFigures>
            </Badge>
          )}
          {builtCount > 0 && (
            <Badge size="sm" tone="success">
              <LiningFigures>{`${builtCount} built`}</LiningFigures>
            </Badge>
          )}
          {summary.substituted > 0 && (
            <Badge size="sm" tone="neutral">
              <LiningFigures>{`${summary.substituted} substituted`}</LiningFigures>
            </Badge>
          )}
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
              <LinkedLogText
                text={diagnostics.join("\n")}
                projectPath={projectPath}
                commit={commit}
                drvIds={drvIds}
                onJumpDrv={jumpToDrv}
              />
            </pre>
          </div>
        )}

        {visibleNodes.length > 0 ? (
          <ul className="min-w-0 divide-y divide-border rounded-md border">
            {visibleNodes.map((node) => (
              <BuildStepRow
                key={node.id}
                node={node}
                focused={focusedDrv !== null && node.drvPath === focusedDrv}
                projectPath={projectPath}
                commit={commit}
                drvIds={drvIds}
                onJumpDrv={jumpToDrv}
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
            Showing the first {nodes.length} of {summary.total} {plural(summary.total, "step")}; view the raw log for
            full output.
          </p>
        )}
      </TabsContent>

      <TabsContent value="timeline" className="grid min-w-0 gap-2">
        <BuildWaterfall nodes={visibleNodes} onSelectDrv={jumpToDrv} />
      </TabsContent>

      <TabsContent value="raw">
        {log.length > 0 ? (
          <pre className={rawLogClass}>
            <LinkedLogText
              text={log}
              projectPath={projectPath}
              commit={commit}
              drvIds={drvIds}
              onJumpDrv={jumpToDrv}
            />
          </pre>
        ) : (
          <p className={caption}>{running ? "Waiting for output…" : "No raw log output."}</p>
        )}
      </TabsContent>
    </Tabs>
  );
}

/**
 * Horizontal critical-path waterfall of derivations, highlighting cache hits vs. slow local builds.
 */
function BuildWaterfall({
  nodes,
  onSelectDrv,
}: {
  nodes: BuildNode[];
  onSelectDrv: (drvPath: string) => void;
}) {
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

  return (
    <div className="flex min-w-0 flex-col gap-2 rounded-md border p-3">
      <div className="flex flex-wrap items-center justify-between gap-2 text-caption text-muted-foreground">
        <div className="flex flex-wrap items-center gap-3">
          <span className="inline-flex items-center gap-1.5">
            <span className="inline-block size-2.5 rounded-xs bg-success" />
            Local build
          </span>
          <span className="inline-flex items-center gap-1.5">
            <span className="inline-block size-2.5 rounded-xs bg-warning" />
            Slowest or running
          </span>
          <span className="inline-flex items-center gap-1.5">
            <span className="inline-block size-2.5 rounded-xs bg-destructive" />
            Failed
          </span>
          <span className="inline-flex items-center gap-1.5">
            <span className="inline-block size-2.5 rounded-xs bg-muted-foreground/40" />
            Cached / copy
          </span>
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
          const isCached = node.kind === "substitute" || node.kind === "copy_path";
          const isBottleneck =
            node.kind === "build" && longestLocalMs > 1000 && duration >= longestLocalMs * 0.75;
          const barClass =
            node.status === "failed"
              ? "bg-destructive"
              : node.status === "running"
                ? "bg-warning"
                : isCached
                  ? "bg-muted-foreground/35"
                  : isBottleneck
                    ? "bg-warning/90"
                    : "bg-success/85";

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
                    : isCached
                      ? "text-muted-foreground"
                      : "text-foreground",
                )}
                title={node.drvPath ?? node.label}
              >
                {node.label}
              </button>
              <div className="relative col-span-6 h-4 overflow-hidden rounded-xs bg-card-muted">
                <div
                  className={cn("absolute top-0.5 bottom-0.5 rounded-xs", barClass)}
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

function LinkedLogText({
  text,
  projectPath,
  commit,
  drvIds,
  onJumpDrv,
}: {
  text: string;
  projectPath?: string;
  commit?: string;
  drvIds?: Set<string>;
  onJumpDrv?: (drvPath: string) => void;
}) {
  if ((!projectPath || !commit) && (!drvIds || drvIds.size === 0)) {
    return <>{text}</>;
  }
  const parts: React.ReactNode[] = [];
  let lastIndex = 0;
  let key = 0;
  LOG_TOKEN_RE.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = LOG_TOKEN_RE.exec(text)) !== null) {
    if (match.index > lastIndex) {
      parts.push(text.slice(lastIndex, match.index));
    }
    const [full, drvPath, fileLoc, lineNum] = match;
    if (drvPath && drvIds?.has(drvPath) && onJumpDrv) {
      parts.push(
        <button
          key={`drv-${key++}`}
          type="button"
          onClick={() => onJumpDrv(drvPath)}
          className="text-accent underline decoration-dotted hover:decoration-solid"
          title="Jump to derivation step"
        >
          {drvPath}
        </button>,
      );
    } else if (fileLoc && lineNum && projectPath && commit) {
      const colonIdx = fileLoc.indexOf(":");
      const relPath = colonIdx === -1 ? fileLoc : fileLoc.slice(0, colonIdx);
      // Compilers print the segments of an include as they are written: `src/./main.c`.
      const cleanPath = resolveRepoPath("", relPath);
      if (cleanPath !== null) {
        const href = `${codeHref(projectPath, commitRev(commit), cleanPath)}#L${lineNum}`;
        parts.push(
          <a key={`file-${key++}`} href={href} className="text-accent hover:underline">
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
  return <>{parts}</>;
}

function BuildStepRow({
  node,
  focused,
  projectPath,
  commit,
  drvIds,
  onJumpDrv,
}: {
  node: BuildNode;
  focused: boolean;
  projectPath?: string;
  commit?: string;
  drvIds: Set<string>;
  onJumpDrv: (drvPath: string) => void;
}) {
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
    ) : node.kind === "substitute" || node.kind === "copy_path" ? (
      <span className="text-muted-foreground" aria-label="Substituted">
        ↓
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
                  const failedPhase = node.status === "failed" && isLast;
                  const runningPhase = node.status === "running" && isLast;
                  return (
                    <BuildPhaseRow
                      key={`${idx}:${phase.name}`}
                      phase={phase}
                      failed={failedPhase}
                      running={runningPhase}
                      defaultOpen={failedPhase || runningPhase}
                      projectPath={projectPath}
                      commit={commit}
                      drvIds={drvIds}
                      onJumpDrv={onJumpDrv}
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
                  <LinkedLogText
                    text={node.logLines.join("\n")}
                    projectPath={projectPath}
                    commit={commit}
                    drvIds={drvIds}
                    onJumpDrv={onJumpDrv}
                  />
                </pre>
              </>
            )}
          </div>
        </CollapsibleContent>
      </Collapsible>
    </li>
  );
}

function BuildPhaseRow({
  phase,
  failed,
  running,
  defaultOpen,
  projectPath,
  commit,
  drvIds,
  onJumpDrv,
}: {
  phase: BuildPhase;
  failed: boolean;
  running: boolean;
  defaultOpen: boolean;
  projectPath?: string;
  commit?: string;
  drvIds: Set<string>;
  onJumpDrv: (drvPath: string) => void;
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
      <Badge size="sm" tone={failed ? "danger" : running ? "warning" : "success"}>
        {failed ? "failed" : running ? "running" : "ok"}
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
      <Collapsible defaultOpen={defaultOpen}>
        <CollapsibleTrigger className="focus-ring flex w-full items-center gap-2 px-2.5 py-1 text-start outline-transparent hover:bg-secondary/40 focus-visible:outline-ring">
          {header}
        </CollapsibleTrigger>
        <CollapsibleContent>
          <div className="border-t border-border px-2.5 py-1.5">
            {phase.logTruncated && (
              <p className="mb-1 text-[11px] text-muted-foreground">Earlier phase lines truncated.</p>
            )}
            <pre className="max-h-64 overflow-auto font-mono text-[12px]/[18px] whitespace-pre-wrap break-words text-foreground">
              <LinkedLogText
                text={phase.logLines.join("\n")}
                projectPath={projectPath}
                commit={commit}
                drvIds={drvIds}
                onJumpDrv={onJumpDrv}
              />
            </pre>
          </div>
        </CollapsibleContent>
      </Collapsible>
    </li>
  );
}
