"use client";

import * as React from "react";
import type { TokenEventBase } from "@pierre/diffs";
import {
  type ScipFileView,
  type ScipLocationLink,
  type ScipOccurrenceView,
  type ScipReferences,
  type ScipSymbolView,
  scipFileOccurrences,
  scipReferences,
  scipSymbol,
} from "$/scip_index";
import { errorMessage } from "@/components/problem";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { PopoverContent, Popover } from "@/components/ui/popover";
import { plural, shortId } from "@/lib/format";
import { codeHref, commitRev, hasUrl } from "@/lib/project-route";

export type ScipFileContext = {
  projectPath: string;
  commitId: string;
  rev: string;
};

/** How long the pointer rests on a symbol before its documentation shows. */
const HOVER_DELAY_MS = 300;

/** Rows that a list shows before "Show all". */
const FIRST_ROWS = 50;

const SYMBOL_OPTIONS = 200;

/** A symbol at a place of the open file. */
type Hit = { symbol: string; name: string; line: number; column: number; isDefinition: boolean };

type Loaded<T> = { status: "loading" } | { status: "failed"; message: string } | { status: "ready"; value: T };

/** The occurrences of a file by their first line, so a pointer move looks at one line only. */
function byLine(data: ScipFileView | null): Map<number, ScipOccurrenceView[]> {
  const lines = new Map<number, ScipOccurrenceView[]>();
  for (const occurrence of data?.occurrences ?? []) {
    for (let line = occurrence.startLine; line <= Math.min(occurrence.endLine, occurrence.startLine + 10); line += 1) {
      const list = lines.get(line);
      if (list) list.push(occurrence);
      else lines.set(line, [occurrence]);
    }
  }
  return lines;
}

/** The narrowest of `occurrences` that covers the column `column` of the line `line`, both from 0. */
function occurrenceAt(occurrences: readonly ScipOccurrenceView[], line: number, column: number): ScipOccurrenceView | null {
  let found: ScipOccurrenceView | null = null;
  let width = Infinity;
  for (const occurrence of occurrences) {
    const start = occurrence.startLine === line ? occurrence.startCol : 0;
    const end = occurrence.endLine === line ? occurrence.endCol : Infinity;
    if (column < start || column >= end || end - start >= width) continue;
    found = occurrence;
    width = end - start;
  }
  return found;
}

/**
 * The column under the pointer. A token can hold more than one identifier (`auth::verify`), and the
 * browser has no caret position inside Pierre's shadow root, but the font is monospaced.
 */
function pointedColumn(token: TokenEventBase, clientX: number): number {
  const rect = token.tokenElement.getBoundingClientRect();
  const share = rect.width === 0 ? 0 : (clientX - rect.left) / rect.width;
  const offset = Math.floor(share * token.tokenText.length);
  return token.lineCharStart + Math.max(0, Math.min(offset, token.tokenText.length - 1));
}

function locationHref(link: ScipLocationLink, scip: ScipFileContext, filePath: string, line: number): string {
  // The open revision stays in the URL while the link stays in it.
  const rev = !link.crossProject && link.commitId === scip.commitId ? scip.rev : commitRev(link.commitId);
  const search = link.crossProject
    ? new URLSearchParams({
        fromProject: scip.projectPath,
        fromRev: scip.rev,
        fromFile: filePath,
        fromLine: String(line + 1),
        ...(link.pinned ? { fromPin: "1" } : {}),
      })
    : undefined;
  // An index can name any path, also one that no URL can have. The root stands in for that.
  const file = hasUrl(link.relativePath) ? link.relativePath : "";
  return `${codeHref(link.projectPath, rev, file, search)}#L${link.startLine + 1}`;
}

type JumpBack = { project: string; label: string; href: string; pinned: boolean };

/** Where a definition link came from. Anyone can write the query, so a bad one gives `null`. */
function readJumpBack(): JumpBack | null {
  const params = new URLSearchParams(window.location.search);
  const project = params.get("fromProject");
  const rev = params.get("fromRev");
  const file = params.get("fromFile");
  if (!project || !rev || !file || !/^[^/]+\/[^/]+$/.test(project)) return null;
  const line = params.get("fromLine");
  const anchored = line !== null && /^[1-9][0-9]{0,8}$/.test(line);
  try {
    return {
      project,
      label: anchored ? `${file}:${line}` : file,
      href: `${codeHref(project, rev, file)}${anchored ? `#L${line}` : ""}`,
      pinned: params.get("fromPin") === "1",
    };
  } catch {
    // `href` refuses a part that a URL can't have, such as `..`.
    return null;
  }
}

/** Runs `load` for the latest `key` only: a slow answer for an earlier one is dropped. */
function useLatest<T>() {
  const [state, setState] = React.useState<{ key: string; loaded: Loaded<T> } | null>(null);
  const latest = React.useRef<string | null>(null);
  const run = React.useCallback((key: string, load: () => Promise<T>) => {
    latest.current = key;
    setState({ key, loaded: { status: "loading" } });
    load().then(
      (value) => {
        if (latest.current === key) setState({ key, loaded: { status: "ready", value } });
      },
      (error: unknown) => {
        if (latest.current === key) setState({ key, loaded: { status: "failed", message: errorMessage(error) } });
      },
    );
  }, []);
  const clear = React.useCallback(() => {
    latest.current = null;
    setState(null);
  }, []);
  React.useEffect(
    () => () => {
      latest.current = null;
    },
    [],
  );
  return { state, run, clear };
}

/**
 * Code intelligence of the open file: loads its symbols without moving its lines, shows the
 * documentation of the one under the pointer, and looks up the definition and the uses of the one
 * clicked. F12 opens the definition of the symbol under the pointer (or else the clicked one) and
 * Shift+F12 lists its uses. Without `scip` it does nothing, not even a request.
 */
export function useScipCodeIntel(scip: ScipFileContext | undefined, filePath: string) {
  const projectPath = scip?.projectPath;
  const commitId = scip?.commitId;
  const [data, setData] = React.useState<ScipFileView | null>(null);
  const [selected, setSelected] = React.useState<Hit | null>(null);
  const [hovered, setHovered] = React.useState<{ hit: Hit; anchor: HTMLElement } | null>(null);
  const [showReferences, setShowReferences] = React.useState(false);
  const [jumpBack, setJumpBack] = React.useState<JumpBack | null>(null);
  const symbol = useLatest<ScipSymbolView>();
  const hover = useLatest<ScipSymbolView>();
  const references = useLatest<ScipReferences>();
  const answers = React.useRef(new Map<string, Promise<ScipSymbolView>>());
  const pointed = React.useRef<{ hit: Hit; token: HTMLElement; timer: number } | null>(null);

  React.useEffect(() => setJumpBack(readJumpBack()), []);

  React.useEffect(() => {
    if (projectPath === undefined || commitId === undefined) return;
    let active = true;
    scipFileOccurrences(projectPath, commitId, filePath).then(
      (view) => {
        if (active) setData(view);
      },
      // Without its symbols the file is still readable, and nothing invites a click.
      () => {},
    );
    return () => {
      active = false;
    };
  }, [projectPath, commitId, filePath]);

  const lines = React.useMemo(() => byLine(data), [data]);

  const hitOf = React.useCallback(
    (occurrence: ScipOccurrenceView): Hit | null => {
      const entry = data?.symbols[occurrence.symbol];
      return entry
        ? {
            symbol: entry.symbol,
            name: entry.displayName,
            line: occurrence.startLine,
            column: occurrence.startCol,
            isDefinition: occurrence.isDefinition,
          }
        : null;
    },
    [data],
  );

  const hitAt = React.useCallback(
    (token: TokenEventBase, clientX: number): Hit | null => {
      const line = token.lineNumber - 1;
      const occurrence = occurrenceAt(lines.get(line) ?? [], line, pointedColumn(token, clientX));
      const hit = occurrence && hitOf(occurrence);
      // An indexer has no name for a local variable, but the text does.
      return hit?.symbol.startsWith("local ") ? { ...hit, name: token.tokenText.trim() || hit.name } : hit;
    },
    [lines, hitOf],
  );

  const lookUp = React.useCallback(
    (name: string): Promise<ScipSymbolView> => {
      if (projectPath === undefined || commitId === undefined) return Promise.reject(new Error("no index"));
      let answer = answers.current.get(name);
      if (!answer) {
        answer = scipSymbol(projectPath, commitId, filePath, name);
        answers.current.set(name, answer);
        answer.catch(() => answers.current.delete(name));
      }
      return answer;
    },
    [projectPath, commitId, filePath],
  );

  const { run: runSymbol, clear: clearSymbol } = symbol;
  const { run: runHover, clear: clearHover } = hover;
  const { run: runReferences, clear: clearReferences } = references;

  const leave = React.useCallback(() => {
    if (pointed.current) {
      window.clearTimeout(pointed.current.timer);
      pointed.current.token.style.removeProperty("cursor");
      pointed.current.token.style.removeProperty("text-decoration");
      pointed.current = null;
    }
    setHovered(null);
    clearHover();
  }, [clearHover]);
  React.useEffect(() => leave, [leave]);

  const select = React.useCallback(
    (hit: Hit) => {
      setSelected(hit);
      setShowReferences(false);
      clearReferences();
      runSymbol(hit.symbol, () => lookUp(hit.symbol));
    },
    [clearReferences, runSymbol, lookUp],
  );

  const clearSelection = React.useCallback(() => {
    setSelected(null);
    setShowReferences(false);
    clearSymbol();
    clearReferences();
  }, [clearSymbol, clearReferences]);

  const findReferences = React.useCallback(
    (hit: Hit) => {
      if (projectPath === undefined || commitId === undefined) return;
      setShowReferences(true);
      runReferences(hit.symbol, () => scipReferences(projectPath, commitId, filePath, hit.symbol));
    },
    [projectPath, commitId, filePath, runReferences],
  );

  const onTokenEnter = React.useCallback(
    (token: TokenEventBase, event: PointerEvent) => {
      leave();
      if (event.pointerType === "touch") return;
      const hit = hitAt(token, event.clientX);
      if (!hit) return;
      const element = token.tokenElement;
      element.style.cursor = "pointer";
      element.style.textDecoration = "underline";
      const timer = window.setTimeout(() => {
        setHovered({ hit, anchor: element });
        runHover(hit.symbol, () => lookUp(hit.symbol));
      }, HOVER_DELAY_MS);
      pointed.current = { hit, token: element, timer };
    },
    [leave, hitAt, runHover, lookUp],
  );

  const onTokenClick = React.useCallback(
    (token: TokenEventBase, event: MouseEvent) => {
      // The end of a text selection is not a click on a symbol.
      if (event.detail > 1) return;
      const hit = hitAt(token, event.clientX);
      if (!hit) return;
      leave();
      select(hit);
    },
    [hitAt, leave, select],
  );

  const hasSymbols = data !== null && data.occurrences.length > 0;
  React.useEffect(() => {
    if (!hasSymbols || !scip) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") return leave();
      if (event.key !== "F12" || event.ctrlKey || event.altKey || event.metaKey) return;
      const hit = pointed.current?.hit ?? selected;
      if (!hit) return;
      event.preventDefault();
      leave();
      select(hit);
      if (event.shiftKey) return findReferences(hit);
      lookUp(hit.symbol).then(
        (view) => {
          const [only, ...others] = view.definitions;
          // With more than one, the panel has the choice.
          if (only && others.length === 0) window.location.assign(locationHref(only, scip, filePath, hit.line));
        },
        // The panel says so.
        () => {},
      );
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [hasSymbols, scip, filePath, selected, leave, select, findReferences, lookUp]);

  return {
    data,
    selected,
    symbol: symbol.state?.loaded ?? null,
    references: references.state?.loaded ?? null,
    showReferences,
    hovered,
    documentation: hover.state?.loaded ?? null,
    jumpBack,
    hitOf,
    select,
    clearSelection,
    findReferences,
    hideReferences: () => setShowReferences(false),
    onTokenEnter,
    onTokenLeave: leave,
    onTokenClick,
  };
}

type Intel = ReturnType<typeof useScipCodeIntel>;

/** What an indexer writes about a symbol: Markdown, mostly a signature in a code block and prose. */
function Documentation({ text }: { text: string }) {
  const parts = text.split(/^```.*$/m);
  return (
    <div className="flex flex-col gap-1.5">
      {parts.map((part, index) => {
        const body = part.trim();
        if (body === "") return null;
        // Between two fences is code.
        return index % 2 === 1 ? (
          <pre key={index} className="overflow-x-auto font-mono text-[12px]/[18px] whitespace-pre-wrap text-foreground">
            {body}
          </pre>
        ) : (
          <p key={index} className="whitespace-pre-wrap text-caption text-muted-foreground">
            {body}
          </p>
        );
      })}
    </div>
  );
}

/** The documentation of the symbol under the pointer. */
export function ScipHoverCard({ intel }: { intel: Intel }) {
  const { hovered, documentation } = intel;
  const view = documentation?.status === "ready" ? documentation.value : null;
  if (!hovered || !view) return null;
  return (
    <Popover open>
      <PopoverContent
        role="tooltip"
        anchor={hovered.anchor}
        side="top"
        align="start"
        initialFocus={false}
        className="pointer-events-none max-h-72 w-auto max-w-lg gap-2"
      >
        {view.documentation ? (
          <Documentation text={view.documentation} />
        ) : (
          <span className="font-mono text-[12px]">{hovered.hit.name}</span>
        )}
        <span className="text-[11px] text-muted-foreground">
          {view.definitions.length > 0 ? "Click for details, F12 for the definition" : "No indexed definition"}
        </span>
      </PopoverContent>
    </Popover>
  );
}

/** The links of `locations`, at first no more than `FIRST_ROWS`. */
function Locations({
  locations,
  href,
  label,
}: {
  locations: readonly ScipLocationLink[];
  href: (link: ScipLocationLink) => string;
  label: (link: ScipLocationLink) => React.ReactNode;
}) {
  const [all, setAll] = React.useState(false);
  const shown = all ? locations : locations.slice(0, FIRST_ROWS);
  return (
    <>
      <ul className="flex max-h-40 flex-col gap-1 overflow-y-auto">
        {shown.map((link) => (
          <li key={`${link.projectPath}:${link.commitId}:${link.relativePath}:${link.startLine}:${link.startCol}`}>
            <a href={href(link)} className="font-mono text-accent hover:text-accent-hover hover:underline">
              {label(link)}
            </a>
          </li>
        ))}
      </ul>
      {shown.length < locations.length && (
        <Button type="button" size="sm" variant="ghost" className="self-start" onClick={() => setAll(true)}>
          Show all {locations.length}
        </Button>
      )}
    </>
  );
}

/** Where a reader who followed a definition came from. */
export function ScipJumpBack({ intel }: { intel: Intel }) {
  const { jumpBack } = intel;
  if (!jumpBack) return null;
  return (
    <div className="flex flex-wrap items-center gap-2 border-b bg-accent-subtle/60 px-3 py-1.5 text-caption text-foreground">
      <span className="min-w-0 break-words">
        Jumped from <span className="font-mono font-semibold">{jumpBack.project}</span>
        {jumpBack.pinned && ", which pins this commit"}
      </span>
      <a href={jumpBack.href} className="ms-auto min-w-0 font-medium break-all text-accent hover:text-accent-hover hover:underline">
        ← Back to {jumpBack.label}
      </a>
    </div>
  );
}

/**
 * The bar under the file, with the panel of the selected symbol over it. It sticks to the bottom of
 * the window: a click far down in a file shows its answer, and the lines stay where they are when
 * the index arrives.
 */
export function ScipPanel({ scip, filePath, intel }: { scip: ScipFileContext; filePath: string; intel: Intel }) {
  const { data, selected, symbol, references, showReferences } = intel;

  /** The first occurrence of each symbol. */
  const symbols = React.useMemo(() => {
    const seen = new Set<number>();
    return (data?.occurrences ?? []).filter((occurrence) => {
      if (seen.has(occurrence.symbol)) return false;
      seen.add(occurrence.symbol);
      return true;
    });
  }, [data]);

  if (!data || symbols.length === 0) return null;
  const linkHref = (link: ScipLocationLink) => locationHref(link, scip, filePath, selected?.line ?? 0);
  // Local variables have no name here, and lie next to where they are used.
  const options = symbols
    .filter((occurrence) => !data.symbols[occurrence.symbol]?.symbol.startsWith("local "))
    .slice(0, SYMBOL_OPTIONS);

  return (
    <div className="sticky bottom-0 z-10 flex flex-col border-t bg-card-muted text-caption">
      {selected && (
        <div className="flex max-h-[45vh] flex-col gap-2 overflow-y-auto border-b bg-card px-3 py-2">
          <div className="flex flex-wrap items-center gap-2">
            <span className="min-w-0 font-mono font-semibold break-all text-foreground">{selected.name}</span>
            {selected.isDefinition && (
              <Badge tone="success" size="sm">
                definition
              </Badge>
            )}
            <span className="font-mono text-muted-foreground">
              L{selected.line + 1}:{selected.column + 1}
            </span>
            <div className="ms-auto flex flex-wrap items-center gap-1.5">
              <Button
                type="button"
                size="sm"
                variant="secondary"
                onClick={() => (showReferences ? intel.hideReferences() : intel.findReferences(selected))}
              >
                {showReferences ? "Hide references" : "Find references"}
              </Button>
              <Button type="button" size="sm" variant="ghost" onClick={intel.clearSelection}>
                Close
              </Button>
            </div>
          </div>

          <div aria-live="polite" className="flex flex-col gap-2">
            {symbol?.status === "loading" && <span className="text-muted-foreground">Looking up the definition…</span>}
            {symbol?.status === "failed" && (
              <span role="alert" className="text-destructive">
                Could not look up the definition: {symbol.message}{" "}
                <button type="button" className="underline" onClick={() => intel.select(selected)}>
                  Try again
                </button>
              </span>
            )}
            {symbol?.status === "ready" && (
              <>
                {symbol.value.documentation && (
                  <div className="max-h-48 overflow-y-auto">
                    <Documentation text={symbol.value.documentation} />
                  </div>
                )}
                {symbol.value.definitions.length > 0 ? (
                  <div className="flex flex-col gap-1">
                    <span className="font-semibold text-muted-foreground">
                      {plural(symbol.value.definitions.length, "Definition")}
                    </span>
                    <Locations
                      key={selected.symbol}
                      locations={symbol.value.definitions}
                      href={linkHref}
                      label={(link) => (
                        <>
                          {link.crossProject && `${link.projectPath}@${shortId(link.commitId)} `}
                          {link.relativePath}:{link.startLine + 1}
                          {link.crossProject && !link.pinned && " (latest, not pinned)"}
                        </>
                      )}
                    />
                  </div>
                ) : (
                  <span className="text-muted-foreground">
                    No definition found: it is outside the indexed projects that you can read.
                  </span>
                )}
              </>
            )}
          </div>

          {showReferences && references && (
            <div aria-live="polite" className="flex flex-col gap-1 border-t pt-2">
              {references.status === "loading" && <span className="text-muted-foreground">Looking for references…</span>}
              {references.status === "failed" && (
                <span role="alert" className="text-destructive">
                  Could not look for references: {references.message}
                </span>
              )}
              {references.status === "ready" && (
                <>
                  <span className="font-semibold text-muted-foreground">
                    {references.value.references.length === 0
                      ? "No references in this project"
                      : `${references.value.truncated ? "First " : ""}${references.value.references.length} ${plural(references.value.references.length, "reference")}`}
                  </span>
                  <Locations
                    key={selected.symbol}
                    locations={references.value.references}
                    href={linkHref}
                    label={(link) => `${link.relativePath}:${link.startLine + 1}:${link.startCol + 1}`}
                  />
                </>
              )}
            </div>
          )}
        </div>
      )}

      <div className="flex flex-wrap items-center gap-2 px-3 py-1.5 text-muted-foreground">
        <Badge tone="accent" size="sm">
          SCIP
        </Badge>
        <span>
          {symbols.length} {plural(symbols.length, "symbol")} · click an identifier for its definition
          {data.truncated && " · only the first ones of this large file"}
        </span>
        {data.inheritedFromCommit && (
          <Badge
            tone="outline"
            size="sm"
            title={`This commit has no index. This one is of its nearest indexed ancestor, ${data.inheritedFromCommit}, and leaves out the lines that changed since.`}
          >
            index of ancestor {shortId(data.inheritedFromCommit)}
          </Badge>
        )}
        <select
          aria-label="Inspect a symbol"
          value={selected?.symbol ?? ""}
          onChange={(event) => {
            const occurrence = options.find((item) => data.symbols[item.symbol]?.symbol === event.target.value);
            const hit = occurrence && intel.hitOf(occurrence);
            if (hit) intel.select(hit);
            else intel.clearSelection();
          }}
          className="ms-auto max-w-56 rounded border border-border bg-background px-2 py-0.5 font-mono text-[12px] text-foreground"
        >
          <option value="">Inspect symbol…</option>
          {selected && !options.some((item) => data.symbols[item.symbol]?.symbol === selected.symbol) && (
            <option value={selected.symbol}>{selected.name}</option>
          )}
          {options.map((occurrence) => (
            <option key={occurrence.symbol} value={data.symbols[occurrence.symbol]?.symbol}>
              {data.symbols[occurrence.symbol]?.displayName} (L{occurrence.startLine + 1})
            </option>
          ))}
        </select>
      </div>
    </div>
  );
}
