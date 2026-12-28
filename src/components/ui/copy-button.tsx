"use client"

import * as React from "react"
import Copy01Icon from "@hugeicons/core-free-icons/Copy01Icon"
import Tick02Icon from "@hugeicons/core-free-icons/Tick02Icon"
import { HugeiconsIcon } from "@hugeicons/react"

import { cn } from "@/lib/utils"
import { Button } from "@/components/ui/button"

const swapIn = [
  "col-start-1 row-start-1 transition-[opacity,scale,filter,var(--theme-color-properties)] duration-base ease-out",
  "opacity-0 scale-80 blur-[2px] group-data-copied/copy-button:opacity-100 group-data-copied/copy-button:scale-100 group-data-copied/copy-button:blur-[0px]",
]

const swapOut = [
  "col-start-1 row-start-1 transition-[opacity,scale,filter,var(--theme-color-properties)] duration-base ease-out",
  "blur-[0px] group-data-copied/copy-button:opacity-0 group-data-copied/copy-button:scale-80 group-data-copied/copy-button:blur-[2px]",
]

/* `copied` turns true on `markCopied()` and back to false `timeout` ms after the last one. */
function useCopied(timeout = 1500) {
  const [copied, setCopied] = React.useState(false)
  const timer = React.useRef<number | undefined>(undefined)

  React.useEffect(() => () => window.clearTimeout(timer.current), [])

  const markCopied = React.useCallback(() => {
    setCopied(true)
    window.clearTimeout(timer.current)
    timer.current = window.setTimeout(() => setCopied(false), timeout)
  }, [timeout])
  return [copied, markCopied] as const
}

/**
 * Copies `value` to the clipboard and confirms with a tick for a moment.
 * `value` may be a function that reads the text when clicked (a fetch); it is
 * written through a `ClipboardItem`, so Safari keeps the click's permission.
 * Without children it is an icon button; with children it is a text button
 * whose label swaps to `copiedLabel`.
 */
function CopyButton({
  value,
  onCopy,
  copiedLabel = "Copied",
  variant = "ghost",
  size,
  className,
  children,
  onClick,
  "aria-label": ariaLabel,
  ...props
}: Omit<React.ComponentProps<typeof Button>, "value" | "onCopy"> & {
  value: string | (() => Promise<string>)
  onCopy?: () => void
  copiedLabel?: string
}) {
  const [copied, markCopied] = useCopied()
  const hasLabel = children != null

  async function handleClick(event: React.MouseEvent<HTMLButtonElement>) {
    onClick?.(event)
    if (event.defaultPrevented) return
    try {
      if (typeof value === "string") {
        await navigator.clipboard.writeText(value)
      } else {
        const text = value().then((body) => new Blob([body], { type: "text/plain" }))
        await navigator.clipboard.write([new ClipboardItem({ "text/plain": text })])
      }
    } catch {
      return
    }
    onCopy?.()
    markCopied()
  }

  return (
    <Button
      data-slot="copy-button"
      data-copied={copied || undefined}
      variant={variant}
      size={size ?? (hasLabel ? "sm" : "icon-sm")}
      aria-label={copied ? copiedLabel : (ariaLabel ?? (hasLabel ? undefined : "Copy"))}
      className={cn("group/copy-button", className)}
      onClick={handleClick}
      {...props}
    >
      {hasLabel ? (
        <span data-slot="copy-button-label" className="grid justify-items-center">
          <span aria-hidden={copied || undefined} className={cn(swapOut)}>
            {children}
          </span>
          <span aria-hidden={!copied || undefined} className={cn(swapIn)}>
            {copiedLabel}
          </span>
        </span>
      ) : (
        <span data-slot="copy-button-icon" aria-hidden className="grid">
          <HugeiconsIcon icon={Copy01Icon} strokeWidth={2} className={cn(swapOut)} />
          <HugeiconsIcon icon={Tick02Icon} strokeWidth={2} className={cn(swapIn)} />
        </span>
      )}
      <span role="status" aria-live="polite" className="sr-only">
        {copied ? copiedLabel : ""}
      </span>
    </Button>
  )
}

/** A plain button that copies `value` and says `copiedLabel` for a moment. `className` gives it its look. */
function CopyTextButton({
  value,
  copiedLabel = "copied ✓",
  children,
  ...props
}: Omit<React.ComponentProps<"button">, "value" | "onClick"> & { value: string; copiedLabel?: string }) {
  const [copied, markCopied] = useCopied(1600)
  return (
    <button type="button" onClick={() => void navigator.clipboard.writeText(value).then(markCopied)} {...props}>
      {copied ? copiedLabel : children}
    </button>
  )
}

export { CopyButton, CopyTextButton, useCopied }
