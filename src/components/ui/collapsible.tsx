"use client"

import * as React from "react"
import { Collapsible as CollapsiblePrimitive } from "@base-ui/react/collapsible"
import ArrowDown01Icon from "@hugeicons/core-free-icons/ArrowDown01Icon"
import ArrowRight01Icon from "@hugeicons/core-free-icons/ArrowRight01Icon"
import { HugeiconsIcon } from "@hugeicons/react"
import { cva, type VariantProps } from "class-variance-authority"

import { cn } from "@/lib/utils"

function Collapsible({ ...props }: React.ComponentProps<typeof CollapsiblePrimitive.Root>) {
  return <CollapsiblePrimitive.Root data-slot="collapsible" {...props} />
}

function CollapsibleTrigger({
  className,
  ...props
}: Omit<React.ComponentProps<typeof CollapsiblePrimitive.Trigger>, "className"> & {
  className?: string
}) {
  return (
    <CollapsiblePrimitive.Trigger
      data-slot="collapsible-trigger"
      className={cn("group/collapsible-trigger", className)}
      {...props}
    />
  )
}

const collapsibleChevronVariants = cva(
  "size-4 shrink-0 text-muted-foreground transition-[rotate,var(--theme-color-properties)] duration-base ease-out",
  {
    variants: {
      variant: {
        // Scale applies before rotate, so the mirrored chevron turns the other way to point down.
        disclosure: [
          "rtl:-scale-x-100 group-data-panel-open/collapsible-trigger:rotate-90",
          "rtl:group-data-panel-open/collapsible-trigger:-rotate-90",
        ],
        expand: "group-data-panel-open/collapsible-trigger:rotate-180",
      },
      side: {
        start: "order-first",
        end: "order-last",
      },
    },
  }
)

/*
 * The chevron reads the trigger's `data-panel-open` through its group, so it also turns
 * inside a trigger rendered as a custom element.
 *
 * The two variants mean different things. `disclosure` points toward the inline end (right,
 * or left in right-to-left text) and turns a quarter toward the panel it reveals, like a tree
 * row, and sits at the start. `expand` points down and flips to point up, like "show more"
 * and "show less", and sits at the end. `side` moves either one with flex `order`, so the
 * trigger must lay out as flex or grid.
 */
function CollapsibleChevron({
  className,
  variant = "disclosure",
  side,
  ...props
}: Omit<React.ComponentProps<typeof HugeiconsIcon>, "icon"> & VariantProps<typeof collapsibleChevronVariants>) {
  const resolvedVariant = variant ?? "disclosure"

  return (
    <HugeiconsIcon
      data-slot="collapsible-chevron"
      data-variant={resolvedVariant}
      aria-hidden
      icon={resolvedVariant === "expand" ? ArrowDown01Icon : ArrowRight01Icon}
      strokeWidth={2}
      className={cn(
        collapsibleChevronVariants({
          variant: resolvedVariant,
          side: side ?? (resolvedVariant === "expand" ? "end" : "start"),
        }),
        className
      )}
      {...props}
    />
  )
}

function CollapsibleContent({
  className,
  ...props
}: Omit<React.ComponentProps<typeof CollapsiblePrimitive.Panel>, "className"> & {
  className?: string
}) {
  return (
    <CollapsiblePrimitive.Panel
      data-slot="collapsible-content"
      className={cn(
        "h-(--collapsible-panel-height) overflow-hidden ease-out",
        "[&[hidden]:not([hidden=until-found])]:hidden",

        // Height follows Base UI's measured var; opacity fades alongside it.
        "transition-[height,opacity,var(--theme-color-properties)] duration-slow",
        "data-starting-style:h-0 data-starting-style:opacity-0",
        "data-ending-style:h-0 data-ending-style:opacity-0 data-ending-style:duration-base",
        className
      )}
      {...props}
    />
  )
}

export { Collapsible, CollapsibleTrigger, CollapsibleChevron, CollapsibleContent, collapsibleChevronVariants }
