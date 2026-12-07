"use client"

import * as React from "react"
import {
  getFiletypeFromFileName,
  getHighlighterIfLoaded,
  getHighlighterOptions,
  getSharedHighlighter,
  registerCustomTheme,
} from "@pierre/diffs"

import { DOGWOMAN_SHIKI_THEME_NAME, dogwomanShikiTheme } from "@/lib/shiki-theme"
import { durationMs, prefersReducedMotion } from "@/lib/utils"

/*
 * Dogwoman's setup for @pierre/diffs, shared by DiffView and ConflictView: the token-driven Shiki
 * theme, the stylesheet injected into Pierre's shadow roots, and the token map for its variables.
 */

/* Registered once per page, including across hot reloads: Pierre logs an error on a second call. */
const THEME_REGISTERED = Symbol.for("dogwoman.diff-view.theme")
const registry = globalThis as typeof globalThis & { [THEME_REGISTERED]?: true }
if (!registry[THEME_REGISTERED]) {
  registry[THEME_REGISTERED] = true
  registerCustomTheme(DOGWOMAN_SHIKI_THEME_NAME, () => Promise.resolve(dogwomanShikiTheme))
}

/*
 * The diff renders inside a shadow root, so neither Tailwind nor the page's theme-fade rules
 * reach its lines. These rules repeat the fade (the head start arrives through the inherited
 * --theme-color-delay), restyle the "line-info" hunk separators, and give the expand buttons
 * Dogwoman's focus ring.
 */
const DIFF_CSS = `
  @media (prefers-reduced-motion: no-preference) {
    *, *::before, *::after {
      transition-property: var(--theme-color-properties);
      transition-duration: var(--theme-color-duration);
      transition-timing-function: var(--ease-out);
      transition-delay: var(--theme-color-delay);
    }
  }
  [data-diffs-header] { background-color: var(--card); }
  [data-diffs-header][data-sticky] { top: var(--diff-sticky-top, 0px); }
  [data-diffs-header] ~ pre { border-top: 1px solid var(--border); }
  [data-separator="line-info"] [data-separator-content],
  [data-separator="line-info"] [data-separator-wrapper] {
    font-family: var(--font-sans);
    font-size: var(--text-caption);
    color: var(--syntax-comment);
    background-color: var(--diff-gutter);
  }
  [data-expand-button] {
    color: var(--syntax-comment);
    border-radius: var(--radius-sm);
    outline: 0 solid transparent;
    outline-offset: -2px;
  }
  [data-expand-button]:hover,
  [data-expand-index] [data-separator-content]:hover {
    color: var(--foreground);
    background-color: var(--secondary-hover);
  }
  [data-expand-button]:focus-visible {
    outline: 2px solid var(--ring);
  }
  [data-line-annotation] { font-family: var(--font-sans); }
  /*
   * Pierre mixes a line's tint into the card at about an eighth of its strength, which leaves it
   * nearly invisible on warm sand. Changed lines and their gutters paint the diff tokens as is.
   */
  [data-line-type="change-addition"]:is([data-line], [data-column-number], [data-gutter-buffer], [data-no-newline]) {
    --diffs-computed-diff-line-bg: var(--diff-add);
  }
  [data-line-type="change-deletion"]:is([data-line], [data-column-number], [data-gutter-buffer], [data-no-newline]) {
    --diffs-computed-diff-line-bg: var(--diff-remove);
  }
  /* Added and removed lines are told apart by color and bar style; screen readers hear a prefix. */
  [data-line][data-line-type="change-addition"]::before,
  [data-line][data-line-type="change-deletion"]::before {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
  }
  [data-line][data-line-type="change-addition"]::before { content: "Added: "; }
  [data-line][data-line-type="change-deletion"]::before { content: "Removed: "; }
  @media (prefers-reduced-motion: reduce) {
    *, *::before, *::after { transition-property: opacity !important; }
  }
`

/*
 * Dogwoman tokens mapped onto Pierre's variables. Pierre picks colors with light-dark(), so the
 * host pins color-scheme to light and the tokens carry both themes, as in FileTree.
 */
const DIFF_VARIABLES = {
  colorScheme: "light",
  "--diffs-font-family": "var(--font-mono)",
  "--diffs-header-font-family": "var(--font-sans)",
  "--diffs-font-size": "13px",
  "--diffs-line-height": "20px",
  "--diffs-light-bg": "var(--card)",
  "--diffs-addition-color-override": "var(--success)",
  "--diffs-deletion-color-override": "var(--destructive)",
  // Selected lines mix this in at a quarter strength; the flash tint keeps them a soft persimmon.
  "--diffs-modified-color-override": "var(--flash)",
  "--diffs-bg-addition-override": "var(--diff-add)",
  "--diffs-bg-addition-number-override": "var(--diff-add)",
  "--diffs-bg-addition-emphasis-override": "var(--diff-add-word)",
  "--diffs-bg-deletion-override": "var(--diff-remove)",
  "--diffs-bg-deletion-number-override": "var(--diff-remove)",
  "--diffs-bg-deletion-emphasis-override": "var(--diff-remove-word)",
  "--diffs-bg-separator-override": "var(--diff-gutter)",
  "--diffs-bg-context-override": "var(--diff-gutter)",
  "--diffs-bg-context-gutter-override": "var(--diff-gutter)",
  "--diffs-bg-buffer-override": "var(--diff-gutter)",
  // Success is 4.0:1 on sand, so line numbers use the darker syntax colors that hold 4.5:1.
  "--diffs-fg-number-override": "var(--syntax-comment)",
  "--diffs-fg-number-addition-override": "var(--syntax-string)",
  "--diffs-fg-number-deletion-override": "var(--syntax-constant)",
  // Pierre darkens the selection color toward black for selected numbers, which sinks below 3:1 in dark.
  "--diffs-selection-number-fg": "var(--foreground)",
} as React.CSSProperties

/* Sets `--diff-sticky-top`, the offset that the sticky file headers keep below a page's own sticky bar. */
function stickyTopStyle(stickyTop: number | string | undefined, style: React.CSSProperties | undefined) {
  if (stickyTop === undefined) return style
  return { "--diff-sticky-top": typeof stickyTop === "number" ? `${stickyTop}px` : stickyTop, ...style } as React.CSSProperties
}

const EXPAND_LABELS = { up: "Show lines above", down: "Show lines below", both: "Show hidden lines" }
const enhancedRoots = new WeakSet<Node>()

/*
 * Pierre's "show more lines" controls are divs with role="button" that only listen for clicks.
 * This gives them a tab stop, a name, and Enter and Space, so unchanged lines open by keyboard.
 */
function enhanceExpandButtons(root: ShadowRoot | HTMLElement) {
  for (const button of root.querySelectorAll<HTMLElement>("[data-expand-button]")) {
    button.tabIndex = 0
    if (button.hasAttribute("data-expand-all-button")) continue
    const direction = button.hasAttribute("data-expand-up") ? "up" : button.hasAttribute("data-expand-down") ? "down" : "both"
    button.setAttribute("aria-label", EXPAND_LABELS[direction])
  }
  if (enhancedRoots.has(root)) return
  enhancedRoots.add(root)
  root.addEventListener("keydown", (event) => {
    const keyboardEvent = event as KeyboardEvent
    const target = keyboardEvent.target as HTMLElement
    if (!target.hasAttribute?.("data-expand-button") || (keyboardEvent.key !== "Enter" && keyboardEvent.key !== " ")) return
    keyboardEvent.preventDefault()
    target.click()
  })
}

/* Tints elements with Snippet's copy flash and fades it out, so a jump shows where it landed. */
function flashElements(elements: Iterable<HTMLElement>) {
  if (prefersReducedMotion()) return
  const flash = getComputedStyle(document.documentElement).getPropertyValue("--flash").trim()
  for (const element of elements) {
    element.animate([{ backgroundColor: flash }, {}], { duration: durationMs("flash"), easing: "ease-in" })
  }
}

/*
 * Whether Pierre's shared highlighter has Dogwoman's theme and the language for `path`. A File
 * that mounts while both are still loading can stay empty in @pierre/diffs 1.6.1, so callers
 * show plain text until this turns true and only then mount Pierre.
 */
function useHighlighterReady(path: string) {
  const lang = getFiletypeFromFileName(path)
  const [readyLang, setReadyLang] = React.useState(() =>
    getHighlighterIfLoaded({ theme: DOGWOMAN_SHIKI_THEME_NAME, lang }) ? lang : null
  )
  React.useEffect(() => {
    if (readyLang === lang) return
    let live = true
    const settle = () => {
      if (live) setReadyLang(lang)
    }
    // A language Pierre can't load still renders, as plain text, so a failure settles too.
    getSharedHighlighter(getHighlighterOptions(lang, { theme: DOGWOMAN_SHIKI_THEME_NAME })).then(settle, settle)
    return () => {
      live = false
    }
  }, [lang, readyLang])
  return readyLang === lang
}

export {
  DIFF_CSS,
  DIFF_VARIABLES,
  DOGWOMAN_SHIKI_THEME_NAME,
  enhanceExpandButtons,
  flashElements,
  stickyTopStyle,
  useHighlighterReady,
}
