"use client";

import * as React from "react";
import type { BuildGraph, BuildNode } from "$/ci_graph";
import { LiningFigures } from "@/components/lining-figures";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Collapsible, CollapsibleChevron, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { formatSeconds, plural } from "@/lib/format";
import { cn } from "@/lib/utils";

const caption = "text-caption text-muted-foreground";
const rawLogClass =
  "max-h-96 overflow-auto rounded-md border bg-card-muted px-3 py-2 font-mono text-[13px]/[20px] whitespace-pre-wrap break-words";

/**
 * Interactive Nix build log viewer backed by structured `@nix` internal-JSON events, with a
 * plain-text raw log tab and download button. Falls back directly to `<pre>` for legacy runs
 * without a build graph.
 */
export function BuildLog({
  graph,
  log,
  running = false,
  downloadName = "sandbox.log",
}: {
  graph: BuildGraph | null;
  log: string;
  running?: boolean;
  downloadName?: string;
}) {
  const [hideSubstituted, setHideSubstituted] = React.useState(false);

  const hasGraph = graph !== null && (graph.nodes.length > 0 || graph.diagnostics.length > 0);
  if (!hasGraph) {
    return <pre className={rawLogClass}>{log}</pre>;
  }

  const { summary, nodes, diagnostics } = graph;
  const builtCount = Math.max(0, summary.succeeded - summary.substituted);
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
    <Tabs defaultValue="steps" className="min-w-0 gap-2.5">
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
              {diagnostics.join("\n")}
            </pre>
          </div>
        )}

        {visibleNodes.length > 0 ? (
          <ul className="min-w-0 divide-y divide-border rounded-md border">
            {visibleNodes.map((node) => (
              <BuildStepRow key={node.id} node={node} />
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
          <pre className={rawLogClass}>{log}</pre>
        ) : (
          <p className={caption}>{running ? "Waiting for output…" : "No raw log output."}</p>
        )}
      </TabsContent>
    </Tabs>
  );
}

function BuildStepRow({ node }: { node: BuildNode }) {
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
      <li className="flex min-w-0 items-center gap-2 px-3 py-1.5">{headerContent}</li>
    );
  }

  return (
    <li className="min-w-0">
      <Collapsible defaultOpen={node.status === "failed"}>
        <CollapsibleTrigger className="focus-ring flex w-full items-center gap-2 px-3 py-1.5 text-start outline-transparent hover:bg-secondary/50 focus-visible:outline-ring">
          {headerContent}
        </CollapsibleTrigger>
        <CollapsibleContent>
          <div className="border-t border-border bg-card-muted px-3 py-2">
            {node.logTruncated && (
              <p className="mb-1 text-caption text-muted-foreground">Earlier lines truncated.</p>
            )}
            <pre className="max-h-72 overflow-auto font-mono text-[12px]/[18px] whitespace-pre-wrap break-words text-foreground">
              {node.logLines.join("\n")}
            </pre>
          </div>
        </CollapsibleContent>
      </Collapsible>
    </li>
  );
}
