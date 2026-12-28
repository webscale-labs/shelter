"use client"

import * as React from "react"
import { Popover as PopoverPrimitive } from "@base-ui/react/popover"

import { part } from "@/components/ui/part"
import { POPUP_MOTION } from "@/components/ui/popup"
import { cn } from "@/lib/utils"

const Popover = PopoverPrimitive.Root

const PopoverTrigger = part(PopoverPrimitive.Trigger, "popover-trigger")

/* Placement props go to the Positioner; everything else styles the Popup. */
function PopoverContent({
  className,
  side = "bottom",
  align = "center",
  sideOffset = 4,
  alignOffset = 0,
  collisionPadding,
  anchor,
  ...props
}: Omit<React.ComponentProps<typeof PopoverPrimitive.Popup>, "className"> &
  Pick<
    PopoverPrimitive.Positioner.Props,
    "side" | "align" | "sideOffset" | "alignOffset" | "collisionPadding" | "anchor"
  > & {
    className?: string
  }) {
  return (
    <PopoverPrimitive.Portal>
      <PopoverPrimitive.Positioner
        data-slot="popover-positioner"
        className="z-50 data-anchor-hidden:pointer-events-none data-anchor-hidden:opacity-0"
        side={side}
        align={align}
        sideOffset={sideOffset}
        alignOffset={alignOffset}
        collisionPadding={collisionPadding}
        anchor={anchor}
      >
        <PopoverPrimitive.Popup
          data-slot="popover-content"
          className={cn(
            "flex w-72 max-w-(--available-width) max-h-(--available-height) flex-col gap-3 overflow-y-auto rounded-md border bg-popover p-3 text-label text-popover-foreground shadow-floating outline-hidden",
            "origin-(--transform-origin)",
            POPUP_MOTION,
            className
          )}
          {...props}
        />
      </PopoverPrimitive.Positioner>
    </PopoverPrimitive.Portal>
  )
}

const PopoverHeader = part("div", "popover-header", "flex flex-col gap-0.5")

const PopoverTitle = part("div", "popover-title", "text-label font-bold")

const PopoverDescription = part("p", "popover-description", "text-caption text-muted-foreground")

export { Popover, PopoverTrigger, PopoverContent, PopoverHeader, PopoverTitle, PopoverDescription }
