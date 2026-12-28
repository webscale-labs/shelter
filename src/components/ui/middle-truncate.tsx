"use client"

import * as React from "react"

import { middleTruncate, useContentWidth, useFontsVersion, useTextStyle } from "@/lib/text-layout"
import { cn } from "@/lib/utils"

/**
 * One line of text that shortens from the middle to fit its box, keeping the start and at least
 * `keepEnd` characters of the end, such as a file extension. It measures with the element's own
 * font before paint and again after a resize or a web font load. Screen readers, the `title`
 * tooltip, and a copied selection get the full text.
 */
function MiddleTruncate({
  children,
  keepEnd = 0,
  className,
  onCopy,
  ...props
}: Omit<React.ComponentProps<"span">, "children"> & {
  children: string
  keepEnd?: number
}) {
  const ref = React.useRef<HTMLSpanElement>(null)
  const style = useTextStyle(ref)
  const width = useContentWidth(ref)
  const fontsVersion = useFontsVersion()

  // Pretext forgets its widths when fonts load, so the font version re-runs the fit.
  const display = React.useMemo(
    () => (style && width !== null ? middleTruncate(children, style, width, keepEnd) : children),
    [children, style, width, keepEnd, fontsVersion]
  )
  const shortened = display !== children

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
      className={cn("relative block min-w-0 whitespace-nowrap", className)}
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
    </span>
  )
}

export { MiddleTruncate }
