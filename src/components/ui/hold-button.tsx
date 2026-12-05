"use client"

import * as React from "react"

import { Button } from "@/components/ui/button"
import { cn, durationMs, isOverAtRest, isSecondaryClick } from "@/lib/utils"

type HoldPhase = "idle" | "holding" | "released" | "confirmed"

/*
 * The fill lives on `::before` under the label, and the button clips it to its radius.
 * It sweeps in linearly from the inline start while held, drains in `duration-base` on an early release, and fades
 * out in place once the hold completes. Under reduced motion it covers the whole button and
 * its opacity ramps up instead.
 */
const holdFill = [
  "relative isolate overflow-hidden [-webkit-touch-callout:none]",
  "before:pointer-events-none before:absolute before:inset-0 before:-z-10 before:origin-left before:bg-plum-950/25 rtl:before:origin-right",
  "data-[variant=primary]:before:bg-sand-100/15 data-[variant=secondary]:before:bg-plum-950/10 data-[variant=ghost]:before:bg-plum-950/10",
  "before:scale-x-0 before:transition-[scale,opacity,var(--theme-color-properties)] before:duration-base before:ease-out",
  "data-[hold=idle]:before:transition-none",
  "data-[hold=holding]:before:scale-x-100 data-[hold=holding]:before:duration-(--hold-duration) data-[hold=holding]:before:ease-linear",
  "data-[hold=confirmed]:before:scale-x-100 data-[hold=confirmed]:before:opacity-0",
  "motion-reduce:before:scale-x-100 motion-reduce:before:opacity-0 motion-reduce:data-[hold=holding]:before:opacity-100",
]

/**
 * Confirms a destructive action only after a press and hold. Holding the primary pointer,
 * Space or Enter for `holdDuration` fires `onConfirm` once, and a short click never confirms.
 * `holdDuration` defaults to `--duration-hold`. The fill fades out when the hold completes, so
 * a `status` set in `onConfirm` takes over cleanly. Holds start only while `status` is idle or
 * unset.
 */
function HoldButton({
  variant = "destructive",
  type = "button",
  status,
  holdDuration,
  onConfirm,
  className,
  style,
  children,
  "aria-describedby": describedBy,
  onPointerDown,
  onPointerUp,
  onPointerMove,
  onPointerLeave,
  onPointerCancel,
  onKeyDown,
  onKeyUp,
  onBlur,
  onContextMenu,
  ...props
}: React.ComponentProps<typeof Button> & {
  onConfirm: () => void
  holdDuration?: number
}) {
  const [phase, setPhase] = React.useState<HoldPhase>("idle")
  const timer = React.useRef<number | undefined>(undefined)
  const confirm = React.useRef(onConfirm)
  const descriptionId = React.useId()

  React.useEffect(() => {
    confirm.current = onConfirm
  })
  React.useEffect(() => () => window.clearTimeout(timer.current), [])

  function start() {
    if ((status !== undefined && status !== "idle") || phase === "holding" || phase === "confirmed") return
    window.clearTimeout(timer.current)
    setPhase("holding")
    timer.current = window.setTimeout(() => {
      setPhase("confirmed")

      // A short buzz confirms the hold on phones that support it. iOS Safari ignores it.
      navigator.vibrate?.(12)
      confirm.current()

      // The fill resets out of sight once its fade ends.
      timer.current = window.setTimeout(() => setPhase("idle"), durationMs("base"))
    }, holdDuration ?? durationMs("hold"))
  }

  function release() {
    if (phase !== "holding") return
    window.clearTimeout(timer.current)
    setPhase("released")
  }

  return (
    <Button
      variant={variant}
      type={type}
      status={status}
      data-hold={phase}
      aria-describedby={describedBy ? `${describedBy} ${descriptionId}` : descriptionId}
      className={cn(holdFill, className)}
      style={
        {
          "--hold-duration": holdDuration === undefined ? "var(--duration-hold)" : `${holdDuration}ms`,
          ...style,
        } as React.CSSProperties
      }
      onPointerDown={(event) => {
        onPointerDown?.(event)
        if (event.button === 0 && event.isPrimary && !isSecondaryClick(event)) start()
      }}
      onPointerUp={(event) => {
        onPointerUp?.(event)
        release()
      }}
      onPointerMove={(event) => {
        onPointerMove?.(event)
        /*
         * Sliding off cancels the hold for good. Coordinates catch it on touch too, where the
         * finger stays captured by the button and `pointerleave` waits for the lift.
         */
        if (!isOverAtRest(event.currentTarget, event.clientX, event.clientY)) release()
      }}
      onPointerLeave={(event) => {
        onPointerLeave?.(event)
        release()
      }}
      onPointerCancel={(event) => {
        onPointerCancel?.(event)
        release()
      }}
      onKeyDown={(event) => {
        onKeyDown?.(event)
        if (!event.repeat && (event.key === " " || event.key === "Enter")) start()
      }}
      onKeyUp={(event) => {
        onKeyUp?.(event)
        if (event.key === " " || event.key === "Enter") release()
      }}
      onBlur={(event) => {
        onBlur?.(event)
        release()
      }}
      onContextMenu={(event) => {
        onContextMenu?.(event)

        // A touch long-press opens the context menu, which would cancel the hold.
        if (phase === "holding") event.preventDefault()
      }}
      {...props}
    >
      {children}
      {/* Hidden content stays out of the accessible name but still describes the button. */}
      <span id={descriptionId} hidden>
        Press and hold to confirm
      </span>
    </Button>
  )
}

export { HoldButton }
