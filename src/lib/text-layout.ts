"use client"

import * as React from "react"
import { flushSync } from "react-dom"
import { clearCache, layout, measureLineStats, measureNaturalWidth, prepare, type PrepareOptions } from "@chenglou/pretext"

/*
 * Text geometry from pretext, so components know where text wraps and how wide it runs before
 * it renders. Measurements follow an element's computed font. Web fonts load late, so a
 * finished load clears pretext's width cache and bumps `useFontsVersion`; read it in any hook
 * or memo that measures so the result follows the real font.
 */

export type TextStyle = {
  /* Canvas font shorthand, e.g. `normal 400 12px Inika, serif`. */
  font: string
  /* CSS letter-spacing in px. */
  letterSpacing: number
  /* Computed line height in px. `normal` resolves to 1.2 × font size. */
  lineHeight: number
}

export type TextLayoutOptions = Pick<PrepareOptions, "whiteSpace" | "wordBreak">

export function textStyleOf(element: Element): TextStyle {
  const style = getComputedStyle(element)
  const size = parseFloat(style.fontSize)
  return {
    font: `${style.fontStyle} ${style.fontWeight} ${style.fontSize} ${style.fontFamily}`,
    letterSpacing: style.letterSpacing === "normal" ? 0 : parseFloat(style.letterSpacing) || 0,
    lineHeight: style.lineHeight === "normal" ? size * 1.2 : parseFloat(style.lineHeight),
  }
}

let fontsVersion = 0
const fontListeners = new Set<() => void>()

// Registered at load so a font that finishes before any component subscribes still clears the cache.
if (typeof document !== "undefined" && document.fonts) {
  document.fonts.addEventListener("loadingdone", () => {
    clearCache()
    fontsVersion++
    for (const listener of fontListeners) listener()
  })
}

function subscribeFonts(listener: () => void) {
  fontListeners.add(listener)
  return () => fontListeners.delete(listener)
}

/* Changes each time web fonts finish loading. */
export function useFontsVersion() {
  return React.useSyncExternalStore(subscribeFonts, () => fontsVersion, () => 0)
}

/*
 * The element's text style, read after layout and again when fonts load. Pass `deps` that
 * change the element's font, such as a size variant.
 */
export function useTextStyle(ref: React.RefObject<Element | null>, deps: React.DependencyList = []) {
  const version = useFontsVersion()
  const [style, setStyle] = React.useState<TextStyle | null>(null)

  React.useLayoutEffect(() => {
    const element = ref.current
    if (!element) return
    const measure = () => {
      const next = textStyleOf(element)
      // A diff header can mount before Pierre inserts its slot. Chrome reports an
      // empty computed font until the header participates in layout.
      if (!next.font.trim()) return false
      setStyle((current) =>
        current &&
          current.font === next.font &&
          current.letterSpacing === next.letterSpacing &&
          current.lineHeight === next.lineHeight
          ? current
          : next
      )
      return true
    }
    if (measure()) return
    setStyle(null)
    const observer = new ResizeObserver(() => {
      if (measure()) observer.disconnect()
    })
    observer.observe(element)
    return () => observer.disconnect()
  }, [ref, version, ...deps])

  return style
}

/*
 * The element's content-box width. It is read before first paint, and a resize re-renders
 * before paint too, so text fitted to the width never shows a frame at the old size.
 */
export function useContentWidth(ref: React.RefObject<Element | null>) {
  const [width, setWidth] = React.useState<number | null>(null)

  React.useLayoutEffect(() => {
    const element = ref.current
    if (!element) return
    const style = getComputedStyle(element)
    const inset =
      (parseFloat(style.paddingLeft) || 0) +
      (parseFloat(style.paddingRight) || 0) +
      (parseFloat(style.borderLeftWidth) || 0) +
      (parseFloat(style.borderRightWidth) || 0)

    // Computed width is exact for boxes; inline elements report `auto` and fall back to their rect.
    const computed = parseFloat(style.width)
    if (Number.isNaN(computed)) setWidth(Math.max(0, element.getBoundingClientRect().width - inset))
    else setWidth(style.boxSizing === "border-box" ? computed - inset : computed)

    const observer = new ResizeObserver(([entry]) => flushSync(() => setWidth(entry.contentRect.width)))
    observer.observe(element)
    return () => observer.disconnect()
  }, [ref])

  return width
}

function prepared(text: string, style: TextStyle, options?: TextLayoutOptions) {
  return prepare(text, style.font, { ...options, letterSpacing: style.letterSpacing })
}

/* Width of the text on one line, breaking only at hard line breaks. */
export function naturalWidth(text: string, style: TextStyle, options?: TextLayoutOptions) {
  return measureNaturalWidth(prepared(text, style, options))
}

/* Line count and widest line when the text wraps at `maxWidth`. */
export function lineStats(text: string, style: TextStyle, maxWidth: number, options?: TextLayoutOptions) {
  return measureLineStats(prepared(text, style, options), maxWidth)
}

/* Height of the text wrapped at `maxWidth`, using the style's line height. */
export function textHeight(text: string, style: TextStyle, maxWidth: number, options?: TextLayoutOptions) {
  return layout(prepared(text, style, options), maxWidth, style.lineHeight).height
}

/*
 * The narrowest box width that wraps the text into the same lines as `maxWidth`. A wrapped box
 * otherwise stays at its max width even when every line ends short of it. The result is rounded
 * up and capped, because at the exact fractional width the browser can wrap the widest line.
 */
export function shrinkWrapWidth(text: string, style: TextStyle, maxWidth: number, options?: TextLayoutOptions) {
  return Math.min(maxWidth, Math.ceil(lineStats(text, style, maxWidth, options).maxLineWidth))
}

const ELLIPSIS = "…"

/*
 * Shortens text to fit `maxWidth` by replacing its middle with an ellipsis, keeping at least
 * `keepEnd` characters at the end, such as a file extension. Text that fits comes back unchanged.
 */
export function middleTruncate(text: string, style: TextStyle, maxWidth: number, keepEnd = 0) {
  // Browsers give the width of a box rounded down to 1/64px, so one that fits the text can seem too narrow.
  if (naturalWidth(text, style) <= maxWidth + 1 / 64) return text
  const graphemes = Array.from(new Intl.Segmenter().segment(text), (part) => part.segment)
  const end = Math.min(keepEnd, graphemes.length)

  const candidate = (kept: number) => {
    const tail = Math.min(kept, Math.max(end, Math.floor(kept / 2)))
    return graphemes.slice(0, kept - tail).join("") + ELLIPSIS + graphemes.slice(graphemes.length - tail).join("")
  }

  // Largest number of kept characters whose candidate still fits.
  let low = 0
  let high = graphemes.length - 1
  while (low < high) {
    const mid = Math.ceil((low + high) / 2)
    if (naturalWidth(candidate(mid), style) <= maxWidth) low = mid
    else high = mid - 1
  }
  return candidate(low)
}

/* Characters to keep after the ellipsis so a file name's extension survives truncation. */
export function extensionLength(name: string) {
  const dot = name.lastIndexOf(".")
  return dot > 0 && name.length - dot <= 8 ? name.length - dot : 0
}

/* Children that render as plain text, joined, or null for anything else, which can't be measured. */
export function plainText(children: React.ReactNode): string | null {
  if (typeof children === "string" || typeof children === "number") return String(children)
  if (Array.isArray(children) && children.every((child) => typeof child === "string" || typeof child === "number")) {
    return children.join("")
  }
  return null
}
