"use client"

import * as React from "react"
import ArrowUp01Icon from "@hugeicons/core-free-icons/ArrowUp01Icon"
import { HugeiconsIcon } from "@hugeicons/react"
import { Toggle as TogglePrimitive } from "@base-ui/react/toggle"
import { cva, type VariantProps } from "class-variance-authority"
import { useAnimate, useReducedMotion } from "motion/react"

import { AnimatedNumber } from "@/components/ui/animated-number"
import { cn, duration, followPress } from "@/lib/utils"

const upvoteVariants = cva(
  [
    "inline-flex shrink-0 items-center justify-center rounded-sm border font-sans tabular-nums select-none",
    "border-border bg-background text-foreground hover:bg-secondary",
    "focus-ring outline-transparent focus-visible:outline-ring",
    "transition-[var(--theme-color-properties),outline-width,outline-offset,scale] duration-base ease-out",
    "active:not-data-press-off:scale-[0.985] press-hit-[0.985]",
    "data-pressed:not-disabled:border-primary data-pressed:not-disabled:bg-primary data-pressed:not-disabled:text-primary-foreground",
    "data-pressed:not-disabled:hover:border-primary-hover data-pressed:not-disabled:hover:bg-primary-hover",
    "data-pressed:focus-visible:outline-ring-primary",
    "disabled:pointer-events-none disabled:bg-disabled disabled:text-disabled-foreground",
  ],
  {
    variants: {
      size: {
        default: "h-[43px] w-12 flex-col gap-0.5 text-label [&_[data-slot=upvote-icon]]:size-4",
        sm: "h-6 gap-1 px-1.5 text-caption [&_[data-slot=upvote-icon]]:size-3.5",
      },
    },
    defaultVariants: {
      size: "default",
    },
  }
)

/**
 * Vote toggle for issues and proposals.
 *
 * `count` excludes the viewer's own vote. The displayed number is
 * `count + (pressed ? 1 : 0)`, so the component stays correct whether
 * `pressed` is controlled or left to `defaultPressed`.
 */
function Upvote({
  className,
  size,
  count,
  pressed: pressedProp,
  defaultPressed = false,
  onPressedChange,
  onPointerDown,
  ...props
}: Omit<TogglePrimitive.Props, "children" | "className"> &
  VariantProps<typeof upvoteVariants> & {
    className?: string
    /** Votes from everyone except the viewer. */
    count: number
  }) {
  const reduceMotion = useReducedMotion() ?? false
  const [iconScope, animateIcon] = useAnimate<HTMLSpanElement>()
  const [uncontrolledPressed, setUncontrolledPressed] = React.useState(defaultPressed)
  const pressed = pressedProp ?? uncontrolledPressed
  const total = count + (pressed ? 1 : 0)

  function handlePressedChange(next: boolean, eventDetails: TogglePrimitive.ChangeEventDetails) {
    onPressedChange?.(next, eventDetails)
    if (eventDetails.isCanceled) return
    if (pressedProp === undefined) setUncontrolledPressed(next)

    // The arrow nudges the way the count rolls, up on a vote and down when it's taken back.
    if (!reduceMotion && iconScope.current) {
      animateIcon(iconScope.current, { y: [0, next ? -2 : 2, 0] }, { duration: duration("slower"), ease: [0.77, 0, 0.175, 1] })
    }
  }

  return (
    <TogglePrimitive
      data-slot="upvote"
      data-size={size ?? "default"}
      pressed={pressed}
      onPressedChange={handlePressedChange}
      onPointerDown={(event) => {
        onPointerDown?.(event)
        followPress(event)
      }}
      className={cn(upvoteVariants({ size, className }))}
      {...props}
    >
      <span ref={iconScope} aria-hidden className="inline-flex">
        <HugeiconsIcon data-slot="upvote-icon" icon={ArrowUp01Icon} strokeWidth={2.5} />
      </span>
      <AnimatedNumber data-slot="upvote-count" aria-hidden value={total} />
      <span className="sr-only">
        Upvote, {total} {total === 1 ? "vote" : "votes"}
      </span>
    </TogglePrimitive>
  )
}

export { Upvote, upvoteVariants }
