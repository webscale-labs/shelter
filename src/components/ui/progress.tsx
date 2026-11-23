"use client"

import * as React from "react"
import { Progress as ProgressPrimitive } from "@base-ui/react/progress"
import { cva, type VariantProps } from "class-variance-authority"

import { cn } from "@/lib/utils"

const progressVariants = cva("", {
  variants: {
    tone: {
      default: "[&_[data-slot=progress-indicator]]:bg-primary",
      accent: "[&_[data-slot=progress-indicator]]:bg-accent",
      warning: "[&_[data-slot=progress-indicator]]:bg-warning",
      destructive: "[&_[data-slot=progress-indicator]]:bg-destructive",
    },
  },
  defaultVariants: {
    tone: "default",
  },
})

/*
 * Base UI sizes the indicator with an inline `width`, so the bar glides by transitioning it.
 * Without a value Base UI marks the parts indeterminate and sets no inline width. The indicator
 * then becomes a short segment that slides across the track on a loop. It keeps sliding under
 * reduced motion, like a spinner. The bar fills from the inline start. In right-to-left text the
 * segment starts from the left edge, like the loop's keyframes expect, and plays them backwards.
 *
 * A bar that climbs to `max` while mounted is finished. A finished bar turns green once it has
 * mostly filled, and with `hideOnComplete` it then holds and fades out. A bar that mounts at
 * `max` shows a static full state, such as a used-up quota, so it keeps its tone. Under reduced
 * motion the width and color snap while opacity still fades.
 */
function Progress({
  className,
  tone,
  value,
  max = 100,
  successOnComplete = true,
  hideOnComplete = false,
  ...props
}: Omit<ProgressPrimitive.Root.Props, "className" | "value"> &
  VariantProps<typeof progressVariants> & {
    className?: string
    value?: number | null
    /** Turns the bar green when it climbs to `max`. */
    successOnComplete?: boolean
    /** Fades the bar out shortly after it climbs to `max`. */
    hideOnComplete?: boolean
  }) {
  const complete = value != null && value >= max
  const [wasComplete, setWasComplete] = React.useState(complete)
  const [finished, setFinished] = React.useState(false)

  // Only a change into the complete state finishes the bar. Mounting complete leaves it unfinished.
  if (complete !== wasComplete) {
    setWasComplete(complete)
    setFinished(complete)
  }

  const success = finished && successOnComplete

  return (
    <ProgressPrimitive.Root
      data-slot="progress"
      data-tone={tone}
      data-finished={finished || undefined}
      data-success={success || undefined}
      value={value ?? null}
      max={max}
      className={cn(
        "relative h-1.5 w-full overflow-hidden rounded-full bg-secondary-hover",
        progressVariants({ tone }),
        "data-success:[&_[data-slot=progress-indicator]]:bg-success",
        hideOnComplete &&
          "transition-[opacity,var(--theme-color-properties)] duration-slow ease-out data-finished:opacity-0 data-finished:delay-progress-hide",
        className
      )}
      {...props}
    >
      <ProgressPrimitive.Track data-slot="progress-track" className="@container size-full">
        <ProgressPrimitive.Indicator
          data-slot="progress-indicator"
          data-success={success || undefined}
          className={cn(
            "h-full w-0 rounded-full transition-[width,background-color] duration-progress ease-out",
            "data-success:delay-[0s,var(--delay-progress-success)]",
            "data-indeterminate:w-[38%] data-indeterminate:animate-indeterminate",
            "rtl:data-indeterminate:mr-auto rtl:data-indeterminate:[animation-direction:reverse]"
          )}
        />
      </ProgressPrimitive.Track>
    </ProgressPrimitive.Root>
  )
}

export { Progress, progressVariants }
