"use client"

import type * as React from "react"
import { Dialog as SheetPrimitive } from "@base-ui/react/dialog"

import { DialogOverlay } from "@/components/ui/dialog"
import { part } from "@/components/ui/part"
import { cn, type WithClassName } from "@/lib/utils"

const Sheet = SheetPrimitive.Root

const SheetTrigger = part(SheetPrimitive.Trigger, "sheet-trigger")

const SheetClose = part(SheetPrimitive.Close, "sheet-close")

/*
 * The panel lies at the inline end, and parks just past that edge while starting and ending. While
 * a dialog opened from the sheet is open, the `::after` layer tints the sheet as Dialog tints a
 * receding parent. The sheet stays put because it hugs an edge.
 */
function SheetContent({ className, ...props }: WithClassName<React.ComponentProps<typeof SheetPrimitive.Popup>>) {
  return (
    <SheetPrimitive.Portal data-slot="sheet-portal">
      <DialogOverlay data-slot="sheet-overlay" className="duration-slower data-ending-style:duration-slow" />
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

const SheetTitle = part(SheetPrimitive.Title, "sheet-title", "font-display text-tab text-foreground")

export { Sheet, SheetClose, SheetContent, SheetTitle, SheetTrigger }
