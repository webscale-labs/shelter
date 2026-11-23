"use client"

import * as React from "react"
import { useRender } from "@base-ui/react/use-render"
import { cva, type VariantProps } from "class-variance-authority"

import { cn } from "@/lib/utils"

const badgeVariants = cva(
  [
    "inline-flex w-fit shrink-0 items-center justify-center gap-1 overflow-hidden whitespace-nowrap rounded-full border border-transparent",
    "transition-(--theme-color-properties) duration-base ease-out",
    "[&>svg]:pointer-events-none [&>svg]:shrink-0",
  ],
  {
    variants: {
      tone: {
        neutral: "bg-secondary text-secondary-foreground [a&]:hover:bg-secondary-hover",
        accent: "bg-accent text-accent-foreground [a&]:hover:bg-accent-hover",
        success: "bg-success text-success-foreground",
        warning: "bg-warning text-warning-foreground",
        danger: "bg-destructive text-destructive-foreground",
        outline: "border-border bg-transparent text-foreground [a&]:hover:bg-secondary",
      },
      size: {
        default: "h-6 px-2 text-label font-bold [&>svg]:size-3.5 [&>[data-slot=badge-dot]]:size-1.5",
        sm: "h-5 px-1.5 text-caption [&>svg]:size-3 [&>[data-slot=badge-dot]]:size-1.25",
      },
    },
    defaultVariants: {
      tone: "neutral",
      size: "default",
    },
  }
)

function Badge({
  className,
  tone,
  size,
  render,
  ...props
}: useRender.ComponentProps<"span"> & VariantProps<typeof badgeVariants>) {
  return useRender({
    defaultTagName: "span",
    render,
    props: {
      "data-slot": "badge",
      "data-tone": tone,
      className: cn(badgeVariants({ tone, size }), className),
      ...props,
    },
  })
}

/*
 * A status dot in the badge's text color. With `pulse` a ring grows out of it and fades on a
 * loop, for running checks and reviews in progress. The ring hides under reduced motion.
 */
function BadgeDot({
  className,
  pulse = false,
  ...props
}: React.ComponentProps<"span"> & { pulse?: boolean }) {
  return (
    <span
      aria-hidden
      data-slot="badge-dot"
      data-pulse={pulse || undefined}
      className={cn(
        "relative inline-block size-1.5 shrink-0 rounded-full bg-current",
        pulse &&
          "after:absolute after:inset-0 after:rounded-full after:bg-current after:animate-status-pulse motion-reduce:after:hidden",
        className
      )}
      {...props}
    />
  )
}

export { Badge, BadgeDot, badgeVariants }
