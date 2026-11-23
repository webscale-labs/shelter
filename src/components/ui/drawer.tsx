"use client"

import * as React from "react"
import { Drawer as DrawerPrimitive } from "@base-ui/react/drawer"

import { cn } from "@/lib/utils"

type WithClassName<Props> = Omit<Props, "className"> & { className?: string }

function Drawer({ ...props }: React.ComponentProps<typeof DrawerPrimitive.Root>) {
  return <DrawerPrimitive.Root data-slot="drawer" {...props} />
}

function DrawerTrigger({ ...props }: React.ComponentProps<typeof DrawerPrimitive.Trigger>) {
  return <DrawerPrimitive.Trigger data-slot="drawer-trigger" {...props} />
}

function DrawerClose({ ...props }: React.ComponentProps<typeof DrawerPrimitive.Close>) {
  return <DrawerPrimitive.Close data-slot="drawer-close" {...props} />
}

function DrawerPortal({ ...props }: React.ComponentProps<typeof DrawerPrimitive.Portal>) {
  return <DrawerPrimitive.Portal data-slot="drawer-portal" {...props} />
}

/*
 * The backdrop thins out as the drawer is dragged toward closed, because Base UI writes the
 * drag's progress to `--drawer-swipe-progress`. It follows the finger with no transition.
 */
function DrawerOverlay({ className, ...props }: WithClassName<DrawerPrimitive.Backdrop.Props>) {
  return (
    <DrawerPrimitive.Backdrop
      data-slot="drawer-overlay"
      className={cn(
        "fixed inset-0 z-50 bg-plum-950/20 supports-backdrop-filter:backdrop-blur-[1px]",
        "opacity-[calc(1-var(--drawer-swipe-progress,0))]",
        "transition-[opacity,var(--theme-color-properties)] duration-slower ease-out data-swiping:duration-0",
        "data-starting-style:opacity-0",
        "data-ending-style:opacity-0 data-ending-style:duration-slow",
        className
      )}
      {...props}
    />
  )
}

/*
 * A bottom drawer that follows a drag 1:1. Base UI damps a drag up past the open position, so
 * the panel rubber-bands, and `--bleed` extends the panel below the screen so that stretch never
 * shows a gap. Released short of halfway, it eases back open. Released past halfway or flicked
 * down, it leaves at the release speed, because Base UI scales `--drawer-swipe-strength` with
 * the remaining distance over the release velocity.
 *
 * With a mouse, drags start from the handle strip; `Drawer.Content` keeps text selectable.
 * Touch drags start anywhere and hand off to scrolling content at its top edge.
 */
function DrawerContent({
  className,
  children,
  ...props
}: WithClassName<DrawerPrimitive.Popup.Props>) {
  return (
    <DrawerPortal>
      <DrawerOverlay />
      <DrawerPrimitive.Viewport data-slot="drawer-viewport" className="fixed inset-0 z-50 flex items-end justify-center">
        <DrawerPrimitive.Popup
          data-slot="drawer-content"
          className={cn(
            "group/drawer relative flex max-h-[calc(85dvh+var(--bleed))] w-full flex-col [--bleed:3rem]",
            "-mb-(--bleed) rounded-t-lg border border-b-0 bg-popover pb-(--bleed) text-label text-popover-foreground shadow-floating outline-hidden",
            "[transform:translateY(var(--drawer-swipe-movement-y,0px))] data-swiping:select-none",
            "transition-[transform,opacity,var(--theme-color-properties)] duration-slower ease-out",
            "data-starting-style:[transform:translateY(100%)]",
            "data-ending-style:[transform:translateY(100%)]",
            "data-ending-style:duration-[max(var(--duration-fast),calc(var(--drawer-swipe-strength,1)*var(--duration-slow)))]",
            "motion-reduce:data-starting-style:opacity-0 motion-reduce:data-ending-style:opacity-0",
            className
          )}
          {...props}
        >
          <div
            data-slot="drawer-handle"
            aria-hidden
            className="group/drawer-handle flex shrink-0 cursor-grab touch-none justify-center pt-2.5 pb-1.5 active:cursor-grabbing"
          >
            <span
              className={cn(
                "h-1 w-10 rounded-full bg-border",
                "transition-[width,var(--theme-color-properties)] duration-base ease-out",
                "group-hover/drawer-handle:w-12 group-hover/drawer-handle:bg-muted-foreground/40",
                "group-data-swiping/drawer:w-14 group-data-swiping/drawer:bg-muted-foreground/60"
              )}
            />
          </div>
          <DrawerPrimitive.Content data-slot="drawer-body" className="flex min-h-0 flex-1 flex-col">
            {children}
          </DrawerPrimitive.Content>
        </DrawerPrimitive.Popup>
      </DrawerPrimitive.Viewport>
    </DrawerPortal>
  )
}

function DrawerHeader({ className, ...props }: React.ComponentProps<"div">) {
  return <div data-slot="drawer-header" className={cn("flex flex-col gap-1 px-4 pt-1.5 pb-3", className)} {...props} />
}

function DrawerFooter({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div data-slot="drawer-footer" className={cn("mt-auto flex flex-col gap-2 border-t p-4", className)} {...props} />
  )
}

function DrawerTitle({ className, ...props }: WithClassName<DrawerPrimitive.Title.Props>) {
  return (
    <DrawerPrimitive.Title
      data-slot="drawer-title"
      className={cn("font-display text-tab text-foreground", className)}
      {...props}
    />
  )
}

function DrawerDescription({ className, ...props }: WithClassName<DrawerPrimitive.Description.Props>) {
  return (
    <DrawerPrimitive.Description
      data-slot="drawer-description"
      className={cn("text-label text-muted-foreground", className)}
      {...props}
    />
  )
}

/* Lets `DrawerIndent` know when any drawer inside it opens. Wrap the app once. */
function DrawerProvider({ ...props }: DrawerPrimitive.Provider.Props) {
  return <DrawerPrimitive.Provider {...props} />
}

/*
 * Wraps the page behind drawers. While one is open, the page recedes to 0.97 and rounds its top
 * corners, as a dialog recedes under a nested dialog. Dragging the drawer down brings the page
 * back in step with the drag. The transition switches off while `--drawer-swipe-progress` is
 * above zero, so the page tracks the finger and eases only on open, close and snap back.
 */
function DrawerIndent({ className, ...props }: WithClassName<DrawerPrimitive.Indent.Props>) {
  return (
    <DrawerPrimitive.Indent
      data-slot="drawer-indent"
      className={cn(
        "origin-[50%_0] [--indent-transition:calc(1-clamp(0,calc(var(--drawer-swipe-progress,0)*100000),1))]",
        "transition-[scale,translate,border-radius] duration-[calc(var(--duration-slower)*var(--indent-transition))] ease-out",
        "data-active:[scale:calc(0.97+0.03*var(--drawer-swipe-progress,0))]",
        "data-active:[translate:0_calc(0.5rem*(1-var(--drawer-swipe-progress,0)))]",
        "data-active:rounded-t-[calc(var(--radius-lg)*(1-var(--drawer-swipe-progress,0)))]",
        className
      )}
      {...props}
    />
  )
}

export {
  Drawer,
  DrawerClose,
  DrawerContent,
  DrawerDescription,
  DrawerFooter,
  DrawerHeader,
  DrawerIndent,
  DrawerOverlay,
  DrawerPortal,
  DrawerProvider,
  DrawerTitle,
  DrawerTrigger,
}
