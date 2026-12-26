"use client";

import * as React from "react";
import type { BuildGraph, BuildNode } from "$/ci_graph";
import { LiningFigures } from "@/components/lining-figures";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Collapsible, CollapsibleChevron, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { formatSeconds, plural } from "@/lib/format";
import { codeHref, commitRev } from "@/lib/project-route";
import { cn } from "@/lib/utils";

const caption = "text-caption text-muted-foreground";
const rawLogClass =
  "max-h-96 overflow-auto rounded-md border bg-card-muted px-3 py-2 font-mono text-[13px]/[20px] whitespace-pre-wrap break-words";

/** Matches `/nix/store/<32-char>-<name>.drv` or relative `path/to/file.ext:123(:45)` locations. */
const LOG_TOKEN_RE =
  /(\/nix\/store\/[0-9a-z]{32}-[A-Za-z0-9+._?=-]{1,180}\.drv)|((?<![A-Za-z0-9_./:-])(?:[A-Za-z0-9_.-]+\/)*[A-Za-z0-9_.-]+\.(?:rs|ts|tsx|js|jsx|mjs|cjs|nix|py|go|c|cc|cpp|h|hpp|zig|sh|toml|json|md|java|cs|rb|lua|ex|exs):([1-9][0-9]{0,6})(?::[0-9]{1,5})?)/g;

/**
 * Interactive Nix build log viewer backed by structured `@nix` internal-JSON events, with cache
 * hit-rate summary, clickable `file:line` & `.drv` links, plain-text raw log tab, and download
 * button. Falls back directly to linked `<pre>` for legacy runs without a build graph.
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
            <Badge size="sm" tone="outline" title={`${summary.substituted} of ${totalFinished} derivations came from cache`}>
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
            <TabsTrigger value="raw">Raw log</TabsTrigger>
          </TabsList>
        </div>
      </div>

      <TabsContent value="steps" className="grid min-w-0 gap-2">
        {diagnostics.length > 0 && (
          <div className="min-w-0 rounded-md border border-destructive/40 bg-destructive/5 px-3 py-2">
            <p className="mb-1 text-caption font-semibold text-destructive">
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
      const cleanPath = relPath.replace(/^\.\//, "");
      if (!cleanPath.includes("..")) {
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

  const hasLogs = node.logLines.length > 0 || node.logTruncated;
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
          </div>
        </CollapsibleContent>
      </Collapsible>
    </li>
  );
}
