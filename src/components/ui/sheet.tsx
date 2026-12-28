"use client"

import type * as React from "react"
import { Dialog as SheetPrimitive } from "@base-ui/react/dialog"

import { cn, type WithClassName } from "@/lib/utils"

function Sheet({ ...props }: React.ComponentProps<typeof SheetPrimitive.Root>) {
  return <SheetPrimitive.Root data-slot="sheet" {...props} />
}

function SheetTrigger({ ...props }: React.ComponentProps<typeof SheetPrimitive.Trigger>) {
  return <SheetPrimitive.Trigger data-slot="sheet-trigger" {...props} />
}

function SheetClose({ ...props }: React.ComponentProps<typeof SheetPrimitive.Close>) {
  return <SheetPrimitive.Close data-slot="sheet-close" {...props} />
}

/*
 * The panel lies at the inline end, and parks just past that edge while starting and ending. While
 * a dialog opened from the sheet is open, the `::after` layer tints the sheet as Dialog tints a
 * receding parent. The sheet stays put because it hugs an edge.
 */
function SheetContent({ className, ...props }: WithClassName<React.ComponentProps<typeof SheetPrimitive.Popup>>) {
  return (
    <SheetPrimitive.Portal data-slot="sheet-portal">
      <SheetPrimitive.Backdrop
        data-slot="sheet-overlay"
        className={cn(
          "fixed inset-0 z-50 bg-plum-950/20 supports-backdrop-filter:backdrop-blur-[1px]",
          "transition-[opacity,var(--theme-color-properties)] duration-slower ease-out",
          "data-starting-style:opacity-0",
          "data-ending-style:opacity-0 data-ending-style:duration-slow"
        )}
      />
      <SheetPrimitive.Popup
        data-slot="sheet-content"
        className={cn(
          "fixed z-50 flex flex-col bg-popover text-label text-popover-foreground shadow-floating outline-hidden",
          "transition-[translate,var(--theme-color-properties)] duration-slower ease-out data-ending-style:duration-slow",
          "after:pointer-events-none after:absolute after:inset-0 after:rounded-[inherit] after:bg-plum-950/8 after:opacity-0",
          "after:transition-[opacity,var(--theme-color-properties)] after:duration-slow after:ease-out data-nested-dialog-open:after:opacity-100",
          "inset-y-0 end-0 h-full w-3/4 border-s sm:max-w-sm",
          "data-starting-style:translate-x-full data-ending-style:translate-x-full",
          "rtl:data-starting-style:-translate-x-full rtl:data-ending-style:-translate-x-full",
          className
        )}
        {...props}
      />
    </SheetPrimitive.Portal>
  )
}

function SheetTitle({ className, ...props }: WithClassName<React.ComponentProps<typeof SheetPrimitive.Title>>) {
  return (
    <SheetPrimitive.Title
      data-slot="sheet-title"
      className={cn("font-display text-tab text-foreground", className)}
      {...props}
    />
  )
}

export { Sheet, SheetClose, SheetContent, SheetTitle, SheetTrigger }
