"use client"

import * as React from "react"
import { Popover as PopoverPrimitive } from "@base-ui/react/popover"

import { cn } from "@/lib/utils"

function Popover({ ...props }: React.ComponentProps<typeof PopoverPrimitive.Root>) {
  return <PopoverPrimitive.Root data-slot="popover" {...props} />
}

function PopoverTrigger({ ...props }: React.ComponentProps<typeof PopoverPrimitive.Trigger>) {
  return <PopoverPrimitive.Trigger data-slot="popover-trigger" {...props} />
}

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
            "transition-[opacity,scale,translate,var(--theme-color-properties)] duration-base ease-out",
            "data-starting-style:scale-[0.97] data-starting-style:opacity-0",
            "data-starting-style:data-[side=bottom]:-translate-y-1 data-starting-style:data-[side=left]:translate-x-1 data-starting-style:data-[side=right]:-translate-x-1 data-starting-style:data-[side=top]:translate-y-1",
            "data-starting-style:data-[side=inline-start]:translate-x-1 data-starting-style:data-[side=inline-end]:-translate-x-1",
            "rtl:data-starting-style:data-[side=inline-start]:-translate-x-1 rtl:data-starting-style:data-[side=inline-end]:translate-x-1",
            "data-ending-style:opacity-0 data-ending-style:duration-fast",
            className
          )}
          {...props}
        />
      </PopoverPrimitive.Positioner>
    </PopoverPrimitive.Portal>
  )
}

function PopoverHeader({ className, ...props }: React.ComponentProps<"div">) {
  return <div data-slot="popover-header" className={cn("flex flex-col gap-0.5", className)} {...props} />
}

function PopoverTitle({ className, ...props }: React.ComponentProps<"div">) {
  return <div data-slot="popover-title" className={cn("text-label font-bold", className)} {...props} />
}

function PopoverDescription({ className, ...props }: React.ComponentProps<"p">) {
  return (
    <p data-slot="popover-description" className={cn("text-caption text-muted-foreground", className)} {...props} />
  )
}

export { Popover, PopoverTrigger, PopoverContent, PopoverHeader, PopoverTitle, PopoverDescription }
