"use client"

import * as React from "react"
import { Dialog as SheetPrimitive } from "@base-ui/react/dialog"
import Cancel01Icon from "@hugeicons/core-free-icons/Cancel01Icon"
import { HugeiconsIcon } from "@hugeicons/react"
import { cva } from "class-variance-authority"

import { Button } from "@/components/ui/button"
import { cn } from "@/lib/utils"

/*
 * Each side parks the panel just past its edge while starting and ending. While a dialog opened
 * from the sheet is open, the `::after` layer tints the sheet as Dialog tints a receding parent.
 * The sheet stays put because it hugs an edge. `inline-start` and `inline-end` follow the reading
 * direction; `left` and `right` stay put.
 */
const sheetVariants = cva(
  [
    "fixed z-50 flex flex-col bg-popover text-label text-popover-foreground shadow-floating outline-hidden",
    "transition-[translate,var(--theme-color-properties)] duration-slower ease-out data-ending-style:duration-slow",
    "after:pointer-events-none after:absolute after:inset-0 after:rounded-[inherit] after:bg-plum-950/8 after:opacity-0",
    "after:transition-[opacity,var(--theme-color-properties)] after:duration-slow after:ease-out data-nested-dialog-open:after:opacity-100",
  ],
  {
    variants: {
      side: {
        top: "inset-x-0 top-0 h-auto rounded-b-lg border-b data-starting-style:-translate-y-full data-ending-style:-translate-y-full",
        right:
          "inset-y-0 right-0 h-full w-3/4 border-l sm:max-w-sm data-starting-style:translate-x-full data-ending-style:translate-x-full",
        bottom:
          "inset-x-0 bottom-0 h-auto rounded-t-lg border-t data-starting-style:translate-y-full data-ending-style:translate-y-full",
        left: "inset-y-0 left-0 h-full w-3/4 border-r sm:max-w-sm data-starting-style:-translate-x-full data-ending-style:-translate-x-full",
        "inline-start": [
          "inset-y-0 start-0 h-full w-3/4 border-e sm:max-w-sm",
          "data-starting-style:-translate-x-full data-ending-style:-translate-x-full",
          "rtl:data-starting-style:translate-x-full rtl:data-ending-style:translate-x-full",
        ],
        "inline-end": [
          "inset-y-0 end-0 h-full w-3/4 border-s sm:max-w-sm",
          "data-starting-style:translate-x-full data-ending-style:translate-x-full",
          "rtl:data-starting-style:-translate-x-full rtl:data-ending-style:-translate-x-full",
        ],
      },
    },
    defaultVariants: {
      side: "inline-end",
    },
  }
)

function Sheet({ ...props }: React.ComponentProps<typeof SheetPrimitive.Root>) {
  return <SheetPrimitive.Root data-slot="sheet" {...props} />
}

function SheetTrigger({ ...props }: React.ComponentProps<typeof SheetPrimitive.Trigger>) {
  return <SheetPrimitive.Trigger data-slot="sheet-trigger" {...props} />
}

function SheetClose({ ...props }: React.ComponentProps<typeof SheetPrimitive.Close>) {
  return <SheetPrimitive.Close data-slot="sheet-close" {...props} />
}

function SheetPortal({ ...props }: React.ComponentProps<typeof SheetPrimitive.Portal>) {
  return <SheetPrimitive.Portal data-slot="sheet-portal" {...props} />
}

function SheetOverlay({
  className,
  ...props
}: Omit<React.ComponentProps<typeof SheetPrimitive.Backdrop>, "className"> & {
  className?: string
}) {
  return (
    <SheetPrimitive.Backdrop
      data-slot="sheet-overlay"
      className={cn(
        "fixed inset-0 z-50 bg-plum-950/20 supports-backdrop-filter:backdrop-blur-[1px]",
        "transition-[opacity,var(--theme-color-properties)] duration-slower ease-out",
        "data-starting-style:opacity-0",
        "data-ending-style:opacity-0 data-ending-style:duration-slow",
        className
      )}
      {...props}
    />
  )
}

function SheetContent({
  className,
  children,
  side = "inline-end",
  showCloseButton = true,
  ...props
}: Omit<React.ComponentProps<typeof SheetPrimitive.Popup>, "className"> & {
  className?: string
  side?: "top" | "right" | "bottom" | "left" | "inline-start" | "inline-end"
  showCloseButton?: boolean
}) {
  return (
    <SheetPortal>
      <SheetOverlay />
      <SheetPrimitive.Popup
        data-slot="sheet-content"
        data-side={side}
        className={cn(
          sheetVariants({ side }),
          showCloseButton && "*:data-[slot=sheet-header]:pe-12",
          className
        )}
        {...props}
      >
        {children}
        {showCloseButton && (
          <SheetPrimitive.Close
            data-slot="sheet-close"
            render={<Button variant="ghost" size="icon-sm" className="absolute end-3.5 top-3.5" />}
          >
            <HugeiconsIcon icon={Cancel01Icon} strokeWidth={2} />
            <span className="sr-only">Close</span>
          </SheetPrimitive.Close>
        )}
      </SheetPrimitive.Popup>
    </SheetPortal>
  )
}

function SheetHeader({ className, ...props }: React.ComponentProps<"div">) {
  return <div data-slot="sheet-header" className={cn("flex flex-col gap-1 p-4", className)} {...props} />
}

function SheetFooter({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="sheet-footer"
      className={cn("mt-auto flex flex-col gap-2 border-t p-4", className)}
      {...props}
    />
  )
}

function SheetTitle({
  className,
  ...props
}: Omit<React.ComponentProps<typeof SheetPrimitive.Title>, "className"> & {
  className?: string
}) {
  return (
    <SheetPrimitive.Title
      data-slot="sheet-title"
      className={cn("font-display text-tab text-foreground", className)}
      {...props}
    />
  )
}

function SheetDescription({
  className,
  ...props
}: Omit<React.ComponentProps<typeof SheetPrimitive.Description>, "className"> & {
  className?: string
}) {
  return (
    <SheetPrimitive.Description
      data-slot="sheet-description"
      className={cn("text-label text-muted-foreground", className)}
      {...props}
    />
  )
}

export {
  Sheet,
  SheetClose,
  SheetContent,
  SheetDescription,
  SheetFooter,
  SheetHeader,
  SheetOverlay,
  SheetPortal,
  SheetTitle,
  SheetTrigger,
  sheetVariants,
}
