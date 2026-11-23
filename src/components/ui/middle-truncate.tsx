"use client"

import * as React from "react"

import { middleTruncate, useContentWidth, useFontsVersion, useTextStyle } from "@/lib/text-layout"
import { cn } from "@/lib/utils"

/* Splits a shortened string back into the head and tail it kept from `text`. */
function splitShortened(text: string, display: string) {
  for (let index = display.indexOf("…"); index !== -1; index = display.indexOf("…", index + 1)) {
    const head = display.slice(0, index)
    const tail = display.slice(index + 1)
    if (text.startsWith(head) && text.endsWith(tail) && head.length + tail.length <= text.length) {
      return { head, middle: text.slice(head.length, text.length - tail.length), tail }
    }
  }
  return null
}

/*
 * Hover waits for `delay-reveal` so a sweeping pointer leaves names short. Reduced motion
 * snaps the width at once, so the text fades in at once too.
 */
const faceRevealed = [
  "group-hover/middle-truncate:visible group-hover/middle-truncate:delay-reveal motion-reduce:group-hover/middle-truncate:delay-0",
  "group-focus-visible/middle-truncate:visible group-focus-visible/middle-truncate:outline-2 group-focus-visible/middle-truncate:-outline-offset-2 group-focus-visible/middle-truncate:outline-ring",
]

const middleRevealed = [
  "group-hover/middle-truncate:grid-cols-[1fr] group-hover/middle-truncate:opacity-100 group-hover/middle-truncate:delay-reveal group-hover/middle-truncate:duration-slow",
  "motion-reduce:group-hover/middle-truncate:delay-0",
  "group-focus-visible/middle-truncate:grid-cols-[1fr] group-focus-visible/middle-truncate:opacity-100 group-focus-visible/middle-truncate:duration-slow",
]

const ellipsisRevealed = [
  "group-hover/middle-truncate:grid-cols-[0fr] group-hover/middle-truncate:opacity-0 group-hover/middle-truncate:delay-reveal group-hover/middle-truncate:duration-slow",
  "motion-reduce:group-hover/middle-truncate:delay-0",
  "group-focus-visible/middle-truncate:grid-cols-[0fr] group-focus-visible/middle-truncate:opacity-0 group-focus-visible/middle-truncate:duration-slow",
]

/**
 * One line of text that shortens from the middle to fit its box, keeping the start and at least
 * `keepEnd` characters of the end, such as a file extension. It measures with the element's own
 * font before paint and again after a resize or a web font load. Screen readers, the `title`
 * tooltip, and a copied selection get the full text.
 *
 * `reveal` lets hover (after `delay-reveal`) or keyboard focus widen a shortened text to its
 * full length. The full text floats over what follows, so the line never reflows.
 *
 * Change `styleKey` when an ancestor changes the text's font, such as a bold active row.
 */
function MiddleTruncate({
  children,
  keepEnd = 0,
  reveal = false,
  styleKey,
  className,
  onCopy,
  ...props
}: Omit<React.ComponentProps<"span">, "children"> & {
  children: string
  keepEnd?: number
  reveal?: boolean
  styleKey?: React.Key | boolean | null
}) {
  const ref = React.useRef<HTMLSpanElement>(null)
  const style = useTextStyle(ref, [styleKey])
  const width = useContentWidth(ref)
  const fontsVersion = useFontsVersion()

  // Pretext forgets its widths when fonts load, so the font version re-runs the fit.
  const display = React.useMemo(
    () => (style && width !== null ? middleTruncate(children, style, width, keepEnd) : children),
    [children, style, width, keepEnd, fontsVersion]
  )
  const shortened = display !== children
  const parts = reveal && shortened ? splitShortened(children, display) : null

  function handleCopy(event: React.ClipboardEvent<HTMLSpanElement>) {
    onCopy?.(event)
    const selection = window.getSelection()
    if (event.defaultPrevented || !shortened || !selection || selection.isCollapsed) return
    const selected = selection.toString()
    const inside = event.currentTarget.contains(selection.anchorNode) && event.currentTarget.contains(selection.focusNode)
    if (!selected.includes(display) && !inside) return
    event.clipboardData.setData("text/plain", selected.includes(display) ? selected.replace(display, children) : children)
    event.preventDefault()
  }

  return (
    <span
      ref={ref}
      data-slot="middle-truncate"
      data-truncated={shortened || undefined}
      title={shortened ? children : undefined}
      tabIndex={parts ? 0 : undefined}
      className={cn(
        "relative block min-w-0 whitespace-nowrap",
        parts && "group/middle-truncate outline-none hover:z-10 focus-visible:z-10",
        className
      )}
      onCopy={handleCopy}
      {...props}
    >
      <span className="sr-only select-none">{children}</span>

      {/* The invisible full text sets the box's max-content width, so a shrink-to-fit parent grows to fit it. */}
      <span aria-hidden className="invisible block h-0 overflow-hidden select-none">
        {children}
      </span>
      <span aria-hidden data-slot="middle-truncate-text" className="block truncate">
        {display}
      </span>
      {parts && (
        // The face lays out inline, so bidi orders its pieces like the shortened text beneath it.
        <span
          aria-hidden
          data-slot="middle-truncate-face"
          className={cn(
            "pointer-events-none invisible absolute -start-1 -top-0.5 block w-max rounded-sm bg-secondary px-1 py-0.5 whitespace-pre select-none",
            "outline-0 outline-transparent outline-solid",
            "transition-[visibility,outline-width,outline-offset,var(--theme-color-properties)] duration-fast ease-out",
            faceRevealed
          )}
        >
          {parts.head}
          <span
            className={cn(
              "inline-grid grid-cols-[1fr] align-top opacity-100",
              "transition-[grid-template-columns,opacity] duration-fast ease-out",
              ellipsisRevealed
            )}
          >
            <span className="overflow-hidden">…</span>
          </span>
          <span
            className={cn(
              "inline-grid grid-cols-[0fr] align-top opacity-0",
              "transition-[grid-template-columns,opacity] duration-fast ease-out",
              middleRevealed
            )}
          >
            <span className="overflow-hidden">{parts.middle}</span>
          </span>
          {parts.tail}
        </span>
      )}
    </span>
  )
}

export { MiddleTruncate }
