"use client";

import * as React from "react";
import { File as PierreFile, type FileOptions } from "@pierre/diffs/react";

import { DIFF_CSS, DIFF_VARIABLES, DOGWOMAN_SHIKI_THEME_NAME, useHighlighterReady } from "@/lib/diffs";

const FILE_OPTIONS = {
  theme: DOGWOMAN_SHIKI_THEME_NAME,
  themeType: "light",
  disableFileHeader: true,
  overflow: "scroll",
  unsafeCSS: DIFF_CSS,
} satisfies FileOptions<undefined, undefined>;

/**
 * The text of a file with line numbers, highlighted for the language of `path`. Plain lines stand
 * in while the highlighter loads, so the page keeps its height.
 */
export function FileView({ path, text }: { path: string; text: string }) {
  const ready = useHighlighterReady(path);
  const file = React.useMemo(() => ({ name: path, contents: text }), [path, text]);
  if (!ready) {
    return (
      <pre aria-busy className="overflow-x-auto px-3 py-2 font-mono text-[13px]/[20px] text-foreground">
        {text}
      </pre>
    );
  }
  return <PierreFile file={file} options={FILE_OPTIONS} style={DIFF_VARIABLES} className="block" />;
}
