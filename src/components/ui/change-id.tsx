"use client"

import * as React from "react"

import { cn } from "@/lib/utils"

/* jj's default log shows this many characters of a change ID. */
const SHORT_LENGTH = 8

const revealed = [
  "group-hover/change-id:bg-secondary group-focus-visible/change-id:bg-secondary group-data-copied/change-id:bg-secondary",
  "group-focus-visible/change-id:outline-2 group-focus-visible/change-id:-outline-offset-2 group-focus-visible/change-id:outline-ring",
]

/*
 * Hover waits for `delay-reveal` so a sweeping pointer leaves the IDs short. Reduced motion
 * snaps the width at once, so the text fades in at once too.
 */
const tailRevealed = [
  "group-hover/change-id:grid-cols-[1fr] group-hover/change-id:opacity-100 group-hover/change-id:delay-reveal group-hover/change-id:duration-slow",
  "motion-reduce:group-hover/change-id:delay-0",
  "group-focus-visible/change-id:grid-cols-[1fr] group-focus-visible/change-id:opacity-100 group-focus-visible/change-id:duration-slow",
  "group-data-copied/change-id:grid-cols-[1fr] group-data-copied/change-id:opacity-100 group-data-copied/change-id:duration-slow",
]

/**
 * A jj change ID that copies itself on click. It shows the first 8 characters with the
 * shortest unique prefix (`prefixLength`) in bold. Hover, keyboard focus, or a copy widens
 * it to the full `id`. The full ID floats over the text that follows, so the line never
 * reflows. A copy tints the ID like a selection and announces "Copied" for `timeout` ms.
 */
function ChangeId({
  id,
  prefixLength,
  timeout = 1500,
  className,
  onClick,
  "aria-label": ariaLabel,
  ...props
}: Omit<React.ComponentProps<"button">, "id"> & {
  id: string
  prefixLength: number
  timeout?: number
}) {
  const [copied, setCopied] = React.useState(false)
  const [flash, setFlash] = React.useState(0)
  const timer = React.useRef<number | undefined>(undefined)

  React.useEffect(() => () => window.clearTimeout(timer.current), [])

  const shortLength = Math.min(id.length, Math.max(SHORT_LENGTH, prefixLength))
  const short = id.slice(0, shortLength)
  const tail = id.slice(shortLength)

  async function handleClick(event: React.MouseEvent<HTMLButtonElement>) {
    onClick?.(event)
    if (event.defaultPrevented) return
    try {
      await navigator.clipboard.writeText(id)
    } catch {
      return
    }
    setFlash((count) => count + 1)
    setCopied(true)
    window.clearTimeout(timer.current)
    timer.current = window.setTimeout(() => setCopied(false), timeout)
  }

  const shortText = (
    <>
      <span className="font-semibold text-foreground">{short.slice(0, prefixLength)}</span>
      <span className="text-muted-foreground">{short.slice(prefixLength)}</span>
    </>
  )

  return (
    <button
      type="button"
      data-slot="change-id"
      data-copied={copied || undefined}
      // An ID reads left to right like code, so its parts and its widening stay put in right-to-left text.
      dir="ltr"
      aria-label={copied ? "Copied" : (ariaLabel ?? `Copy change ID ${short}`)}
      className={cn(
        "group/change-id relative inline-block whitespace-nowrap align-baseline font-mono text-label outline-none select-none",
        "hover:z-10 focus-visible:z-10 data-copied:z-10",
        className
      )}
      onClick={handleClick}
      {...props}
    >
      {/* The invisible copy holds the short ID's width in the line. */}
      <span aria-hidden className="invisible">
        {shortText}
      </span>
      <span
        data-slot="change-id-face"
        aria-hidden
        className={cn(
          "absolute -top-0.5 -left-1 isolate flex w-max rounded-sm px-1 py-0.5",
          "outline-0 outline-transparent outline-solid",
          "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
          revealed
        )}
      >
        {flash > 0 && (
          <span
            key={flash}
            data-slot="change-id-flash"
            className="pointer-events-none absolute inset-0 -z-10 rounded-[inherit] transition-colors duration-flash ease-in starting:bg-flash"
          />
        )}
        {shortText}
        {tail && (
          <span
            data-slot="change-id-tail"
            className={cn(
              "grid grid-cols-[0fr] text-muted-foreground opacity-0",
              "transition-[grid-template-columns,opacity,var(--theme-color-properties)] duration-fast ease-out",
              tailRevealed
            )}
          >
            <span className="overflow-hidden">{tail}</span>
          </span>
        )}
      </span>
      <span role="status" aria-live="polite" className="sr-only">
        {copied ? "Copied" : ""}
      </span>
    </button>
  )
}

export { ChangeId }
