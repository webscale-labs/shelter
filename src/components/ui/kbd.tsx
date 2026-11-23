"use client"

import * as React from "react"

import { cn } from "@/lib/utils"

// Single characters match case-insensitively, so Shift+K still presses a K key.
function normalizeKey(key: string) {
  return key.length === 1 ? key.toLowerCase() : key
}

const pressedKeys = new Set<string>()
const listeners = new Set<() => void>()

function emit() {
  for (const listener of listeners) listener()
}

function clearPressed() {
  if (pressedKeys.size === 0) return
  pressedKeys.clear()
  emit()
}

function onKeyDown(event: KeyboardEvent) {
  const key = normalizeKey(event.key)
  if (pressedKeys.has(key)) return
  pressedKeys.add(key)
  emit()
}

function onKeyUp(event: KeyboardEvent) {
  // macOS skips keyup for keys pressed while Meta is held, so releasing Meta clears every key.
  if (event.key === "Meta") {
    clearPressed()
    return
  }

  if (pressedKeys.delete(normalizeKey(event.key))) emit()
}

function onVisibilityChange() {
  if (document.hidden) clearPressed()
}

// The capture phase sees keys that other handlers stop. The listeners never prevent defaults.
function attach() {
  document.addEventListener("keydown", onKeyDown, true)
  document.addEventListener("keyup", onKeyUp, true)
  document.addEventListener("visibilitychange", onVisibilityChange)
  window.addEventListener("blur", clearPressed)
}

function detach() {
  document.removeEventListener("keydown", onKeyDown, true)
  document.removeEventListener("keyup", onKeyUp, true)
  document.removeEventListener("visibilitychange", onVisibilityChange)
  window.removeEventListener("blur", clearPressed)
  pressedKeys.clear()
}

function subscribe(listener: () => void) {
  if (listeners.size === 0) attach()
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
    if (listeners.size === 0) detach()
  }
}

function subscribeNever() {
  return () => {}
}

// Kbds with keys share one document listener, attached while at least one of them is mounted.
function useKeyPressed(keys: string | string[] | undefined) {
  const list = keys === undefined ? [] : Array.isArray(keys) ? keys : [keys]
  const signature = list.map(normalizeKey).join("\n")

  const getSnapshot = React.useCallback(
    () => signature !== "" && signature.split("\n").some((key) => pressedKeys.has(key)),
    [signature]
  )

  return React.useSyncExternalStore(signature ? subscribe : subscribeNever, getSnapshot, () => false)
}

function Kbd({
  className,
  keys,
  ...props
}: React.ComponentProps<"kbd"> & {
  /** KeyboardEvent.key values that press this key while held. Single letters match in any case. */
  keys?: string | string[]
}) {
  const pressed = useKeyPressed(keys)

  return (
    <kbd
      data-slot="kbd"
      data-pressed={pressed ? "" : undefined}
      className={cn(
        "pointer-events-none inline-flex h-5 w-fit min-w-5 shrink-0 items-center justify-center gap-1 rounded-sm border bg-background px-1",
        "font-sans text-caption text-muted-foreground select-none",
        "[&_svg:not([class*='size-'])]:size-3",
        keys !== undefined &&
          "transition-[translate,var(--theme-color-properties)] duration-fast ease-out data-pressed:translate-y-px data-pressed:border-sand-400 data-pressed:bg-secondary",
        className
      )}
      {...props}
    />
  )
}

function KbdGroup({ className, ...props }: React.ComponentProps<"kbd">) {
  return (
    <kbd
      data-slot="kbd-group"
      className={cn("inline-flex items-center gap-1", className)}
      {...props}
    />
  )
}

export { Kbd, KbdGroup }
