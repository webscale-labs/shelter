import type { PointerEvent as ReactPointerEvent } from "react"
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
      animate: ["shake", "status-pulse"],
    },
    classGroups: {
      "font-size": [
        { text: ["display", "title", "tagline-xl", "tagline", "lead", "tab", "body", "label", "caption", "code"] },
      ],
      duration: [{ duration: ["fast", "base", "slow", "slower", "draw", "flash"] }],
      delay: [{ delay: ["draw", "reveal"] }],
    },
  },
})

/** A component's props with `className` narrowed to a string, as `cn` merges it. */
export type WithClassName<Props> = Omit<Props, "className"> & { className?: string }

/** The `--ease-out` token, for the Web Animations API. */
export const EASE_OUT = "cubic-bezier(0.23, 1, 0.32, 1)"

export function prefersReducedMotion(): boolean {
  return window.matchMedia("(prefers-reduced-motion: reduce)").matches
}

/** Whether `target` takes typed text, so a bare key press belongs to it. */
export function isEditableTarget(target: EventTarget | null | undefined): boolean {
  return target instanceof HTMLElement && (target.isContentEditable || target.closest("input, textarea, select") !== null)
}

/** Whether a click on a link opens it in this tab: the primary button, without a key that opens another one. */
export function isPlainClick(event: Pick<MouseEvent, "button" | "metaKey" | "ctrlKey" | "shiftKey" | "altKey">): boolean {
  return event.button === 0 && !event.metaKey && !event.ctrlKey && !event.shiftKey && !event.altKey
}

/** The elements of `selector` that show: a control can have a copy for each size of the window. */
export function shownElements(selector: string): HTMLElement[] {
  return Array.from(document.querySelectorAll<HTMLElement>(selector)).filter((element) => element.getClientRects().length > 0)
}

/** Whether this runs on macOS or iOS, where Command takes Control's role. */
export function isApplePlatform(): boolean {
  return typeof navigator !== "undefined" && /^(Mac|iP)/.test(navigator.platform)
}

type DurationToken = "fast" | "base" | "slow" | "slower" | "bump" | "flash" | "blink"

const DEFAULT_DURATIONS: Record<DurationToken, number> = {
  fast: 100,
  base: 150,
  slow: 200,
  slower: 260,
  bump: 240,
  flash: 700,
  blink: 200,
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

/*
 * Whether a point lies inside an element's box at rest. The box keeps its layout size around its
 * on-screen center, so a press scale can't move the edge under a resting pointer.
 */
function isOverAtRest(element: HTMLElement, x: number, y: number): boolean {
  const box = element.getBoundingClientRect()
  const centerX = box.left + box.width / 2
  const centerY = box.top + box.height / 2
  return Math.abs(x - centerX) <= element.offsetWidth / 2 && Math.abs(y - centerY) <= element.offsetHeight / 2
}

/*
 * Whether a press is a secondary click: the right button, or Control with the primary button on
 * macOS, where that gesture opens the context menu. Controls that act on press skip these, so a
 * secondary click only brings up the context menu.
 */
export function isSecondaryClick(event: { button: number; ctrlKey: boolean }): boolean {
  if (event.button === 2) return true
  return event.button === 0 && event.ctrlKey && isApplePlatform()
}

/*
 * Keeps a pressed control's look honest while the pointer wanders. A press clicks only if it ends
 * over the control, but `:active` holds while the pointer is off it. Call this from `onPointerDown`:
 * until that pointer comes up, the control carries `data-press-off` whenever the pointer is outside
 * it, so press styles written `active:not-data-press-off:` let go there and come back with the
 * pointer. It checks coordinates rather than `pointerleave`, because a touch stays captured by the
 * element it started on and never leaves it. Keyboard presses and secondary clicks never set it.
 */
export function followPress(event: ReactPointerEvent<HTMLElement>) {
  if (event.button !== 0 || !event.isPrimary || isSecondaryClick(event)) return
  const control = event.currentTarget
  const { pointerId } = event
  const doc = control.ownerDocument

  const onMove = (move: PointerEvent) => {
    if (move.pointerId !== pointerId) return
    control.toggleAttribute("data-press-off", !isOverAtRest(control, move.clientX, move.clientY))
  }
  const onEnd = (end: PointerEvent) => {
    if (end.pointerId !== pointerId) return
    control.removeAttribute("data-press-off")
    doc.removeEventListener("pointermove", onMove, true)
    doc.removeEventListener("pointerup", onEnd, true)
    doc.removeEventListener("pointercancel", onEnd, true)
  }
  doc.addEventListener("pointermove", onMove, true)
  doc.addEventListener("pointerup", onEnd, true)
  doc.addEventListener("pointercancel", onEnd, true)
}
