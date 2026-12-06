"use client";

import * as React from "react";
import { File as PierreFile, type FileOptions, type SelectedLineRange } from "@pierre/diffs/react";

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
 * The text of a file with line numbers, highlighted for the language of `path`. Plain lines stand
 * in while the highlighter loads, so the page keeps its height. The URL fragment `#L{n}` (a link
 * of the Symbols tab) selects line `n` and scrolls it into view.
 */
export function FileView({ path, text }: { path: string; text: string }) {
  const ready = useHighlighterReady(path);
  const file = React.useMemo(() => ({ name: path, contents: text }), [path, text]);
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
      {ready ? (
        <PierreFile file={file} options={FILE_OPTIONS} selectedLines={selected} style={DIFF_VARIABLES} className="block" />
      ) : (
        <pre aria-busy className="overflow-x-auto px-3 py-2 font-mono text-[13px]/[20px] text-foreground">
          {text}
        </pre>
      )}
    </div>
  );
}
