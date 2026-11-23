"use client"

import type * as React from "react"
import Drag01Icon from "@hugeicons/core-free-icons/Drag01Icon"
import { HugeiconsIcon } from "@hugeicons/react"
import { Group, Panel, Separator } from "react-resizable-panels"
import type { GroupImperativeHandle, PanelImperativeHandle } from "react-resizable-panels"

import { cn } from "@/lib/utils"

type ResizablePanelGroupProps = React.ComponentProps<typeof Group>
type ResizablePanelProps = React.ComponentProps<typeof Panel>
type ResizableHandleProps = React.ComponentProps<typeof Separator> & {
  withHandle?: boolean
}
type ResizablePanelGroupImperativeHandle = GroupImperativeHandle
type ResizablePanelImperativeHandle = PanelImperativeHandle

function ResizablePanelGroup({
  className,
  orientation = "horizontal",
  resizeTargetMinimumSize = { coarse: 28, fine: 16 },
  ...props
}: ResizablePanelGroupProps) {
  return (
    <Group
      data-slot="resizable-panel-group"
      data-orientation={orientation}
      orientation={orientation}
      resizeTargetMinimumSize={resizeTargetMinimumSize}
      className={cn("h-full w-full min-h-0 min-w-0", className)}
      {...props}
    />
  )
}

function ResizablePanel({ className, ...props }: ResizablePanelProps) {
  return (
    <Panel
      data-slot="resizable-panel"
      className={cn("min-h-0 min-w-0", className)}
      {...props}
    />
  )
}

function ResizableHandle({
  className,
  withHandle = false,
  children,
  ...props
}: ResizableHandleProps) {
  return (
    <Separator
      data-slot="resizable-handle"
      className={cn(
        "group/resizable-handle relative z-10 flex shrink-0 items-center justify-center bg-border text-muted-foreground outline-none",
        "aria-[orientation=vertical]:w-px aria-[orientation=vertical]:self-stretch aria-[orientation=vertical]:cursor-col-resize",
        "aria-[orientation=horizontal]:h-px aria-[orientation=horizontal]:w-full aria-[orientation=horizontal]:cursor-row-resize",
        "after:absolute after:inset-0 after:bg-transparent aria-[orientation=vertical]:after:-inset-x-2 aria-[orientation=horizontal]:after:-inset-y-2",
        "transition-(--theme-color-properties) duration-base ease-out motion-reduce:transition-none",
        "data-[separator=hover]:bg-accent/50 data-[separator=hover]:text-accent",
        "data-[separator=active]:bg-accent data-[separator=active]:text-accent",
        "focus-visible:bg-accent focus-visible:text-accent focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background",
        "aria-disabled:cursor-default aria-disabled:opacity-50",
        className
      )}
      {...props}
    >
      {withHandle && (
        <span
          data-slot="resizable-grip"
          aria-hidden="true"
          className={cn(
            "relative z-10 flex h-6 w-4 items-center justify-center rounded-sm border border-border bg-background pointer-events-none",
            "group-aria-[orientation=horizontal]/resizable-handle:h-4 group-aria-[orientation=horizontal]/resizable-handle:w-6",
            "transition-(--theme-color-properties) duration-base ease-out motion-reduce:transition-none",
            "group-data-[separator=hover]/resizable-handle:border-accent/50 group-data-[separator=active]/resizable-handle:border-accent",
            "group-focus-visible/resizable-handle:border-accent"
          )}
        >
          <HugeiconsIcon
            icon={Drag01Icon}
            strokeWidth={2}
            className="size-3 group-aria-[orientation=horizontal]/resizable-handle:rotate-90"
          />
        </span>
      )}
      {children}
    </Separator>
  )
}

export {
  ResizablePanelGroup,
  ResizablePanel,
  ResizableHandle,
  type ResizablePanelGroupProps,
  type ResizablePanelProps,
  type ResizableHandleProps,
  type ResizablePanelGroupImperativeHandle,
  type ResizablePanelImperativeHandle,
}
