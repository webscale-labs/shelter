"use client"

import * as React from "react"
import { PreviewCard as HoverCardPrimitive } from "@base-ui/react/preview-card"

import { cn } from "@/lib/utils"

type HoverCardProps<Payload = unknown> = HoverCardPrimitive.Root.Props<Payload> & {
  openDelay?: number
  closeDelay?: number
}

const HoverCardDelayContext = React.createContext({ openDelay: 600, closeDelay: 300 })

function HoverCard<Payload = unknown>({
  openDelay = 600,
  closeDelay = 300,
  ...props
}: HoverCardProps<Payload>) {
  const delays = React.useMemo(() => ({ openDelay, closeDelay }), [openDelay, closeDelay])

  return (
    <HoverCardDelayContext value={delays}>
      <HoverCardPrimitive.Root {...props} />
    </HoverCardDelayContext>
  )
}

type HoverCardTriggerProps<Payload = unknown> = Omit<HoverCardPrimitive.Trigger.Props<Payload>, "className"> & {
  className?: string
}

function HoverCardTrigger<Payload = unknown>({
  className,
  delay,
  closeDelay,
  ...props
}: HoverCardTriggerProps<Payload>) {
  const delays = React.useContext(HoverCardDelayContext)

  return (
    <HoverCardPrimitive.Trigger
      data-slot="hover-card-trigger"
      className={cn(
        "rounded-sm focus-ring outline-transparent focus-visible:outline-ring",
        "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
        className
      )}
      delay={delay ?? delays.openDelay}
      closeDelay={closeDelay ?? delays.closeDelay}
      {...props}
    />
  )
}

type HoverCardContentProps = Omit<HoverCardPrimitive.Popup.Props, "className"> &
  Pick<
    HoverCardPrimitive.Positioner.Props,
    | "side"
    | "align"
    | "sideOffset"
    | "alignOffset"
    | "anchor"
    | "positionMethod"
    | "collisionBoundary"
    | "collisionPadding"
    | "collisionAvoidance"
    | "sticky"
    | "disableAnchorTracking"
  > & {
    className?: string
  }

function HoverCardContent({
  className,
  side = "bottom",
  align = "center",
  sideOffset = 4,
  alignOffset = 0,
  anchor,
  positionMethod,
  collisionBoundary,
  collisionPadding,
  collisionAvoidance,
  sticky,
  disableAnchorTracking,
  ...props
}: HoverCardContentProps) {
  return (
    <HoverCardPrimitive.Portal>
      <HoverCardPrimitive.Positioner
        data-slot="hover-card-positioner"
        className="z-50 data-anchor-hidden:pointer-events-none data-anchor-hidden:opacity-0"
        side={side}
        align={align}
        sideOffset={sideOffset}
        alignOffset={alignOffset}
        anchor={anchor}
        positionMethod={positionMethod}
        collisionBoundary={collisionBoundary}
        collisionPadding={collisionPadding}
        collisionAvoidance={collisionAvoidance}
        sticky={sticky}
        disableAnchorTracking={disableAnchorTracking}
      >
        <HoverCardPrimitive.Popup
          data-slot="hover-card-content"
          className={cn(
            "flex w-72 max-w-(--available-width) max-h-(--available-height) flex-col gap-3 overflow-y-auto rounded-md border bg-popover p-3 text-label text-popover-foreground shadow-floating outline-hidden",
            "origin-(--transform-origin)",
            "transition-[opacity,translate,var(--theme-color-properties)] duration-base ease-out",
            "data-starting-style:opacity-0",
            "data-starting-style:data-[side=bottom]:-translate-y-1 data-starting-style:data-[side=left]:translate-x-1 data-starting-style:data-[side=right]:-translate-x-1 data-starting-style:data-[side=top]:translate-y-1",
            "data-starting-style:data-[side=inline-start]:translate-x-1 data-starting-style:data-[side=inline-end]:-translate-x-1",
            "rtl:data-starting-style:data-[side=inline-start]:-translate-x-1 rtl:data-starting-style:data-[side=inline-end]:translate-x-1",
            "data-ending-style:opacity-0 data-ending-style:duration-fast",
            "motion-reduce:transition-none motion-reduce:translate-none",
            className
          )}
          {...props}
        />
      </HoverCardPrimitive.Positioner>
    </HoverCardPrimitive.Portal>
  )
}

export { HoverCard, HoverCardTrigger, HoverCardContent }
export type { HoverCardProps, HoverCardTriggerProps, HoverCardContentProps }
