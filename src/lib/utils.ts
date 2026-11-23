import { createCn } from "cn/config"

/*
 * Teach the merger Dogwoman's theme names. Without them `text-label` would read as a
 * color, `shadow-floating` would not override other shadows, and `duration-fast` would
 * not replace `duration-slow`.
 */
export const cn = createCn({
  extend: {
    theme: {
      shadow: ["floating", "kennel"],
      animate: ["shimmer", "shake", "indeterminate", "status-pulse", "pop-in", "draw"],
    },
    classGroups: {
      "font-size": [
        { text: ["display", "title", "tagline-xl", "tagline", "lead", "tab", "body", "label", "caption", "code"] },
      ],
      duration: [{ duration: ["fast", "base", "slow", "slower", "draw", "progress", "flash"] }],
      delay: [{ delay: ["draw", "progress-hide", "reveal"] }],
    },
  },
})

type DurationToken = "fast" | "base" | "slow" | "slower" | "hold" | "bump" | "flash"

const DEFAULT_DURATIONS: Record<DurationToken, number> = {
  fast: 100,
  base: 150,
  slow: 200,
  slower: 260,
  hold: 1000,
  bump: 240,
  flash: 700,
}

/**
 * Reads a `--duration-*` token from the theme in milliseconds, so JS animations follow the
 * same timings as CSS. Falls back to the default scale before the stylesheet loads or
 * outside the browser.
 */
export function durationMs(token: DurationToken): number {
  if (typeof document === "undefined") return DEFAULT_DURATIONS[token]
  const raw = getComputedStyle(document.documentElement).getPropertyValue(`--duration-${token}`).trim()
  const value = parseFloat(raw)
  if (Number.isNaN(value)) return DEFAULT_DURATIONS[token]
  return raw.endsWith("ms") ? value : value * 1000
}

/** `durationMs` in seconds, the unit `motion` takes. */
export function duration(token: DurationToken): number {
  return durationMs(token) / 1000
}
