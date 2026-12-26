"use client";

import * as React from "react";
import {
  type ScipFileView,
  type ScipLocationLink,
  type ScipOccurrenceView,
  scipDefinition,
  scipFileOccurrences,
  scipReferences,
} from "$/scip_index";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { shortId } from "@/lib/format";
import { codeHref, commitRev } from "@/lib/project-route";

export type ScipFileContext = {
  projectPath: string;
  commitId: string;
  rev: string;
};

/** Short human-readable label for a SCIP symbol descriptor. */
export function scipDisplayName(symbol: string): string {
  const parts = symbol.split(" ");
  const descriptor = parts.length >= 5 ? parts.slice(4).join(" ") : symbol;
  const cleaned = descriptor
    .replace(/\.$/, "")
    .replace(/#$/, "")
    .replace(/\(\)$/, "")
    .replaceAll("().", ".")
    .replaceAll("#", "::")
    .replaceAll("/", "::")
    .replace(/^:+|:+$/g, "");
  return cleaned || symbol;
}

/** Finds a SCIP occurrence on a 0-based line matching a clicked identifier token or column. */
export function matchScipOccurrence(
  occurrences: readonly ScipOccurrenceView[],
  zeroBasedLine: number,
  col: number | null,
  word: string | null,
): ScipOccurrenceView | null {
  const onLine = occurrences.filter((occ) => occ.startLine <= zeroBasedLine && occ.endLine >= zeroBasedLine);
  if (onLine.length === 0) return null;
  if (col !== null) {
    const exact = onLine.find((occ) => {
      const start = occ.startLine === zeroBasedLine ? occ.startCol : 0;
      const end = occ.endLine === zeroBasedLine ? occ.endCol : Number.MAX_SAFE_INTEGER;
      return col >= start && col <= end;
    });
    if (exact) return exact;
  }
  if (word) {
    const lower = word.toLowerCase();
    const byWord = onLine.find((occ) => {
      const name = scipDisplayName(occ.symbol).toLowerCase();
      const leaf = name.split(/[:./]/).at(-1) ?? name;
      return leaf === lower || name.endsWith(lower);
    });
    if (byWord) return byWord;
  }
  return onLine[0] ?? null;
}

/** Extracts the identifier word around `offset` in `lineText`. */
export function wordAtOffset(lineText: string, offset: number): string | null {
  if (!lineText) return null;
  const idx = Math.max(0, Math.min(offset, lineText.length - 1));
  const isIdent = (ch: string) => /[A-Za-z0-9_$]/.test(ch);
  let start = idx;
  let end = idx;
  if (!isIdent(lineText[start] ?? "") && start > 0 && isIdent(lineText[start - 1] ?? "")) {
    start -= 1;
    end -= 1;
  }
  if (!isIdent(lineText[start] ?? "")) return null;
  while (start > 0 && isIdent(lineText[start - 1] ?? "")) start -= 1;
  while (end < lineText.length && isIdent(lineText[end] ?? "")) end += 1;
  return lineText.slice(start, end) || null;
}

function buildLocationHref(link: ScipLocationLink, origin: ScipFileContext, originPath: string, originLine: number): string {
  const rev = commitRev(link.commitId);
  const search = link.crossProject
    ? new URLSearchParams({
        fromProject: origin.projectPath,
        fromRev: origin.rev,
        fromFile: originPath,
        fromLine: String(originLine),
      })
    : undefined;
  return `${codeHref(link.projectPath, rev, link.relativePath, search)}#L${link.startLine + 1}`;
}

type JumpBackOrigin = {
  project: string;
  rev: string;
  file: string;
  line: number | null;
};

function readJumpBackOrigin(): JumpBackOrigin | null {
  if (typeof window === "undefined") return null;
  const params = new URLSearchParams(window.location.search);
  const project = params.get("fromProject");
  const rev = params.get("fromRev");
  const file = params.get("fromFile");
  if (!project || !rev || !file) return null;
  const rawLine = Number(params.get("fromLine"));
  return {
    project,
    rev,
    file,
    line: Number.isFinite(rawLine) && rawLine > 0 ? rawLine : null,
  };
}

/**
 * Asynchronous SCIP code-intelligence hook & chrome bar for `FileView`: loads occurrences without
 * layout shift, resolves click-to-definition (including cross-project pinned commits), and lists
 * references inline.
 */
export function useScipCodeIntel(scip: ScipFileContext | undefined, filePath: string) {
  const [data, setData] = React.useState<ScipFileView | null>(null);
  const [selected, setSelected] = React.useState<ScipOccurrenceView | null>(null);
  const [definitions, setDefinitions] = React.useState<ScipLocationLink[] | null>(null);
  const [references, setReferences] = React.useState<ScipLocationLink[] | null>(null);
  const [loadingDefs, setLoadingDefs] = React.useState(false);
  const [loadingRefs, setLoadingRefs] = React.useState(false);
  const [showRefs, setShowRefs] = React.useState(false);
  const [jumpBack, setJumpBack] = React.useState<JumpBackOrigin | null>(null);

  React.useEffect(() => {
    setJumpBack(readJumpBackOrigin());
  }, [filePath]);

  React.useEffect(() => {
    setData(null);
    setSelected(null);
    setDefinitions(null);
    setReferences(null);
    setShowRefs(false);
    if (!scip) return;
    let active = true;
    scipFileOccurrences(scip.projectPath, scip.commitId, filePath).then(
      (view) => {
        if (active) setData(view);
      },
      () => {
        if (active) setData(null);
      },
    );
    return () => {
      active = false;
    };
  }, [scip?.projectPath, scip?.commitId, filePath]);

  const inspectOccurrence = React.useCallback(
    (occ: ScipOccurrenceView) => {
      if (!scip) return;
      setSelected(occ);
      setDefinitions(null);
      setReferences(null);
      setShowRefs(false);
      setLoadingDefs(true);
      scipDefinition(scip.projectPath, scip.commitId, occ.symbol).then(
        (links) => {
          setDefinitions(links);
          setLoadingDefs(false);
        },
        () => {
          setDefinitions([]);
          setLoadingDefs(false);
        },
      );
    },
    [scip],
  );

  const toggleReferences = React.useCallback(() => {
    if (!scip || !selected) return;
    if (showRefs) {
      setShowRefs(false);
      return;
    }
    setShowRefs(true);
    if (references !== null) return;
    setLoadingRefs(true);
    scipReferences(scip.projectPath, scip.commitId, selected.symbol).then(
      (links) => {
        setReferences(links);
        setLoadingRefs(false);
      },
      () => {
        setReferences([]);
        setLoadingRefs(false);
      },
    );
  }, [scip, selected, showRefs, references]);

  const clearSelection = React.useCallback(() => {
    setSelected(null);
    setDefinitions(null);
    setReferences(null);
    setShowRefs(false);
  }, []);

  return {
    data,
    selected,
    definitions,
    references,
    loadingDefs,
    loadingRefs,
    showRefs,
    jumpBack,
    inspectOccurrence,
    toggleReferences,
    clearSelection,
  };
}

export function ScipCodeBanner({
  scip,
  filePath,
  intel,
}: {
  scip: ScipFileContext;
  filePath: string;
  intel: ReturnType<typeof useScipCodeIntel>;
}) {
  const {
    data,
    selected,
    definitions,
    references,
    loadingDefs,
    loadingRefs,
    showRefs,
    jumpBack,
    inspectOccurrence,
    toggleReferences,
    clearSelection,
  } = intel;

  const uniqueSymbols = React.useMemo(() => {
    if (!data) return [];
    const seen = new Set<string>();
    const list: ScipOccurrenceView[] = [];
    for (const occ of data.occurrences) {
      if (seen.has(occ.symbol)) continue;
      seen.add(occ.symbol);
      list.push(occ);
    }
    return list;
  }, [data]);

  if (!jumpBack && (!data || data.occurrences.length === 0)) {
    return null;
  }

  return (
    <div className="flex flex-col border-b bg-card-muted/50 text-caption">
      {jumpBack && (
        <div className="flex flex-wrap items-center gap-2 border-b bg-accent-subtle/60 px-3 py-1.5 text-foreground">
          <span>
            Jumped from <span className="font-mono font-semibold">{jumpBack.project}</span> (pinned via{" "}
            <span className="font-mono">flake.lock</span>)
          </span>
          <a
            href={`${codeHref(jumpBack.project, jumpBack.rev, jumpBack.file)}${jumpBack.line ? `#L${jumpBack.line}` : ""}`}
            className="ms-auto font-medium text-accent hover:text-accent-hover hover:underline"
          >
            ← Back to {jumpBack.file}
            {jumpBack.line ? `:${jumpBack.line}` : ""}
          </a>
        </div>
      )}

      {data && data.occurrences.length > 0 && (
        <div className="flex flex-wrap items-center gap-2 px-3 py-1.5 text-muted-foreground">
          <Badge tone="accent" size="sm">
            SCIP
          </Badge>
          <span>
            {uniqueSymbols.length} {uniqueSymbols.length === 1 ? "symbol" : "symbols"} · click any identifier to go to
            definition
          </span>
          {data.inheritedFromCommit && (
            <Badge
              tone="outline"
              size="sm"
              title={`Index inherited from nearest indexed ancestor commit ${data.inheritedFromCommit}`}
            >
              ancestor {shortId(data.inheritedFromCommit)}
            </Badge>
          )}
          <div className="ms-auto flex items-center gap-1.5">
            <label className="sr-only" htmlFor="scip-symbol-select">
              Inspect SCIP symbol
            </label>
            <select
              id="scip-symbol-select"
              value={selected?.symbol ?? ""}
              onChange={(event) => {
                const occ = uniqueSymbols.find((item) => item.symbol === event.target.value);
                if (occ) inspectOccurrence(occ);
                else clearSelection();
              }}
              className="max-w-56 rounded border border-border bg-background px-2 py-0.5 font-mono text-[12px] text-foreground"
            >
              <option value="">Inspect symbol…</option>
              {uniqueSymbols.slice(0, 100).map((occ) => (
                <option key={occ.symbol} value={occ.symbol}>
                  {scipDisplayName(occ.symbol)} (L{occ.startLine + 1})
                </option>
              ))}
            </select>
          </div>
        </div>
      )}

      {selected && (
        <div className="flex flex-col gap-2 border-t bg-card px-3 py-2">
          <div className="flex flex-wrap items-center gap-2">
            <span className="font-mono font-semibold text-foreground">{scipDisplayName(selected.symbol)}</span>
            {selected.isDefinition && (
              <Badge tone="success" size="sm">
                definition
              </Badge>
            )}
            <span className="font-mono text-muted-foreground">
              L{selected.startLine + 1}:{selected.startCol + 1}
            </span>
            <div className="ms-auto flex flex-wrap items-center gap-1.5">
              <Button type="button" size="sm" variant="secondary" onClick={toggleReferences}>
                {showRefs ? "Hide references" : "Find references"}
              </Button>
              <Button type="button" size="sm" variant="ghost" onClick={clearSelection}>
                Close
              </Button>
            </div>
          </div>

          {selected.documentation && (
            <p className="whitespace-pre-wrap text-caption text-muted-foreground">{selected.documentation}</p>
          )}

          <div className="flex flex-wrap items-center gap-2">
            <span className="font-semibold text-muted-foreground">Definition:</span>
            {loadingDefs ? (
              <span className="text-muted-foreground">Resolving…</span>
            ) : definitions && definitions.length > 0 ? (
              definitions.map((link, index) => (
                <a
                  key={`${link.projectPath}:${link.commitId}:${link.relativePath}:${link.startLine}:${index}`}
                  href={buildLocationHref(link, scip, filePath, selected.startLine + 1)}
                  className="inline-flex items-center gap-1 rounded border border-border bg-secondary/40 px-2 py-0.5 font-mono text-foreground hover:bg-secondary"
                >
                  {link.crossProject && (
                    <Badge tone="accent" size="sm">
                      {link.projectPath}@{shortId(link.commitId)}
                    </Badge>
                  )}
                  <span>
                    {link.relativePath}:{link.startLine + 1}
                  </span>
                </a>
              ))
            ) : (
              <span className="text-muted-foreground">No indexed definition found (external or unindexed package).</span>
            )}
          </div>

          {showRefs && (
            <div className="flex flex-col gap-1 border-t pt-2">
              <span className="font-semibold text-muted-foreground">
                References{references ? ` (${references.length})` : ""}:
              </span>
              {loadingRefs ? (
                <span className="text-muted-foreground">Loading references…</span>
              ) : references && references.length > 0 ? (
                <ul className="flex max-h-40 flex-col gap-1 overflow-y-auto">
                  {references.map((ref, index) => (
                    <li key={`${ref.relativePath}:${ref.startLine}:${ref.startCol}:${index}`}>
                      <a
                        href={`${codeHref(ref.projectPath, commitRev(ref.commitId), ref.relativePath)}#L${ref.startLine + 1}`}
                        className="font-mono text-accent hover:text-accent-hover hover:underline"
                      >
                        {ref.relativePath}:{ref.startLine + 1}:{ref.startCol + 1}
                      </a>
                    </li>
                  ))}
                </ul>
              ) : (
                <span className="text-muted-foreground">No references recorded in this commit's SCIP index.</span>
              )}
            </div>
          )}
        </div>
      )}
    </div>
  );
}
