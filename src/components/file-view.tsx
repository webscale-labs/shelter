"use client";

import * as React from "react";
import { File as PierreFile, type FileOptions, type SelectedLineRange } from "@pierre/diffs/react";
import { getHighlighterIfLoaded } from "@pierre/diffs";

import { DIFF_CSS, DIFF_VARIABLES, DOGWOMAN_SHIKI_THEME_NAME, useHighlighterReady } from "@/lib/diffs";

const FILE_OPTIONS = {
  theme: DOGWOMAN_SHIKI_THEME_NAME,
  themeType: "light",
  disableFileHeader: true,
  overflow: "scroll",
  unsafeCSS: DIFF_CSS,
} satisfies FileOptions<undefined, undefined>;

/* `--diffs-line-height` of `DIFF_VARIABLES`, and the plain lines' `leading-[20px]`. */
const LINE_HEIGHT = 20;

/** The 1-based line that the URL fragment `#L{n}` names, or `null`. */
function hashLine(): number | null {
  const match = /^#L([1-9][0-9]*)$/.exec(window.location.hash);
  return match ? Number(match[1]) : null;
}

/**
 * The text of a file with line numbers, highlighted for the language of `path`. The URL fragment
 * `#L{n}` (a link of the Symbols tab) selects line `n` and scrolls it into view.
 *
 * Nothing moves while the highlighter loads. Once it has the theme (any page with code loaded it
 * before), a file whose language is still loading renders through Pierre as plain text, then in
 * color. Before that (the first load of a page) `PlainFile` stands in with Pierre's geometry.
 */
export function FileView({ path, text }: { path: string; text: string }) {
  const ready = useHighlighterReady(path);
  const plain = !ready && getHighlighterIfLoaded({ theme: DOGWOMAN_SHIKI_THEME_NAME, lang: "text" }) !== undefined;
  const file = React.useMemo(
    () => (plain ? { name: path, contents: text, lang: "text" as const } : { name: path, contents: text }),
    [path, text, plain],
  );
  const [line, setLine] = React.useState<number | null>(null);
  const marker = React.useRef<HTMLDivElement>(null);

  React.useEffect(() => {
    const follow = () => setLine(hashLine());
    follow();
    window.addEventListener("hashchange", follow);
    return () => window.removeEventListener("hashchange", follow);
  }, []);
  React.useEffect(() => {
    if (line !== null) marker.current?.scrollIntoView({ block: "center" });
  }, [line, ready]);

  const selected = React.useMemo<SelectedLineRange | null>(() => (line === null ? null : { start: line, end: line }), [line]);
  return (
    <div className="relative">
      {line !== null && (
        <div ref={marker} aria-hidden className="pointer-events-none absolute inset-x-0" style={{ top: (line - 1) * LINE_HEIGHT, height: LINE_HEIGHT }} />
      )}
      {ready || plain ? (
        <PierreFile file={file} options={FILE_OPTIONS} selectedLines={selected} style={DIFF_VARIABLES} className="block" />
      ) : (
        <PlainFile text={text} />
      )}
    </div>
  );
}

/**
 * The file as Pierre lays it out, without colors: its padding, a line per `\n` (a final newline
 * ends in an empty, numbered line), and a gutter of the numbers' width plus 2ch before and 1ch
 * and 2px after them (measured against Pierre 1.6.1), so the switch to Pierre neither moves nor
 * resizes anything.
 */
function PlainFile({ text }: { text: string }) {
  const count = text.split("\n").length;
  const numbers = Array.from({ length: count }, (_, index) => index + 1).join("\n");
  return (
    <pre aria-busy className="flex overflow-x-auto bg-card py-2 font-mono text-[13px]/[20px] text-foreground">
      <span
        aria-hidden
        className="sticky left-0 shrink-0 bg-card ps-[2ch] pe-[calc(1ch+2px)] text-right text-(--syntax-comment) select-none"
        style={{ minWidth: `calc(${String(count).length + 3}ch + 2px)` }}
      >
        {numbers}
      </span>
      <code className="px-[1ch]">{text}</code>
    </pre>
  );
}
