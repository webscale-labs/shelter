"use client"

import * as React from "react"
import { Dialog as DialogPrimitive } from "@base-ui/react/dialog"
import Cancel01Icon from "@hugeicons/core-free-icons/Cancel01Icon"
import { HugeiconsIcon } from "@hugeicons/react"

import { Button } from "@/components/ui/button"
import { part } from "@/components/ui/part"
import { cn, durationMs, EASE_OUT, prefersReducedMotion, type WithClassName } from "@/lib/utils"

/* Dialog hands DialogContent this ref so a refused dismiss can pulse the popup. */
const DialogPopupRefContext = React.createContext<React.RefObject<HTMLDivElement | null> | null>(null)

/*
 * The popup pulses once when it refuses to close. Every outside press under
 * `disablePointerDismissal` counts as refused. An outside press or Escape also counts when
 * `onOpenChange` cancels it or a controlled `open` stays true.
 */
function Dialog({
  disablePointerDismissal = false,
  open,
  onOpenChange,
  ...props
}: React.ComponentProps<typeof DialogPrimitive.Root>) {
  const popupRef = React.useRef<HTMLDivElement>(null)
  const pulseRef = React.useRef<Animation>(null)
  const openRef = React.useRef(open)

  React.useLayoutEffect(() => {
    openRef.current = open
  })

  /* Swells the popup to 1.015 and back. Under reduced motion the tint layer blinks instead. */
  const pulse = () => {
    const popup = popupRef.current
    if (!popup) return
    pulseRef.current?.cancel()
    const reduceMotion = prefersReducedMotion()
    const [property, rest, peak] = reduceMotion ? ["opacity", "0", "1"] : ["scale", "1", "1.015"]
    pulseRef.current = popup.animate(
      [
        { [property]: rest, easing: EASE_OUT },
        { [property]: peak, easing: EASE_OUT, offset: 0.35 },
        { [property]: rest },
      ],
      { duration: durationMs("bump"), pseudoElement: reduceMotion ? "::after" : null }
    )
  }

  const handleOpenChange = (nextOpen: boolean, eventDetails: DialogPrimitive.Root.ChangeEventDetails) => {
    const { reason } = eventDetails

    /* Dialog refuses pointer dismissals itself, because Base UI drops them silently under the prop. */
    if (!nextOpen && disablePointerDismissal && (reason === "outside-press" || reason === "focus-out")) {
      eventDetails.cancel()
      if (reason === "outside-press") pulse()
      return
    }
    onOpenChange?.(nextOpen, eventDetails)
    if (nextOpen || (reason !== "outside-press" && reason !== "escape-key")) return
    if (eventDetails.isCanceled) {
      pulse()
    } else if (open !== undefined) {
      requestAnimationFrame(() => {
        if (openRef.current) pulse()
      })
    }
  }

  return (
    <DialogPopupRefContext value={popupRef}>
      <DialogPrimitive.Root data-slot="dialog" open={open} onOpenChange={handleOpenChange} {...props} />
    </DialogPopupRefContext>
  )
}

const DialogTrigger = part(DialogPrimitive.Trigger, "dialog-trigger")

const DialogClose = part(DialogPrimitive.Close, "dialog-close")

const DialogOverlay = part(
  DialogPrimitive.Backdrop,
  "dialog-overlay",
  "fixed inset-0 z-50 bg-plum-950/20 supports-backdrop-filter:backdrop-blur-[1px]",
  "transition-[opacity,var(--theme-color-properties)] duration-slow ease-out",
  "data-starting-style:opacity-0",
  "data-ending-style:opacity-0 data-ending-style:duration-base"
)

/*
 * The slide and zoom live in `transform` so they compose with the centering `translate`
 * (callers such as CommandDialog override that translate without losing the motion).
 * While a nested dialog is open, the popup recedes with `scale`, 0.97 per open level, and
 * its `::after` layer tints it. The refused-dismiss pulse animates `scale` too.
 */
const DIALOG_POPUP = [
  "fixed top-1/2 left-1/2 z-50 grid w-full max-w-[calc(100%-2rem)] -translate-x-1/2 -translate-y-1/2 gap-3.5 sm:max-w-[420px]",
  "rounded-lg border bg-popover p-4 text-label text-popover-foreground shadow-floating outline-hidden",
  "transition-[opacity,transform,scale,var(--theme-color-properties)] duration-slow ease-out",
  "data-starting-style:opacity-0 data-starting-style:[transform:translateY(0.5rem)_scale(0.97)]",
  "data-ending-style:opacity-0 data-ending-style:[transform:scale(0.97)] data-ending-style:duration-base",
  "data-nested-dialog-open:[scale:pow(0.97,var(--nested-dialogs))]",
  "after:pointer-events-none after:absolute after:inset-0 after:rounded-[inherit] after:bg-plum-950/8 after:opacity-0",
  "after:transition-[opacity,var(--theme-color-properties)] after:duration-slow after:ease-out data-nested-dialog-open:after:opacity-100",
]

function DialogContent({
  className,
  overlayClassName,
  children,
  showCloseButton = true,
  ...props
}: WithClassName<Omit<React.ComponentProps<typeof DialogPrimitive.Popup>, "ref">> & {
  overlayClassName?: string
  showCloseButton?: boolean
}) {
  const popupRef = React.useContext(DialogPopupRefContext)

  return (
    <DialogPrimitive.Portal data-slot="dialog-portal">
      <DialogOverlay className={overlayClassName} />
      <DialogPrimitive.Popup
        ref={popupRef}
        data-slot="dialog-content"
        className={cn(
          DIALOG_POPUP,
          showCloseButton && "*:data-[slot=dialog-header]:pe-8",
          className
        )}
        {...props}
      >
        {children}
        {showCloseButton && (
          <DialogPrimitive.Close
            data-slot="dialog-close"
            render={<Button variant="ghost" size="icon-sm" className="absolute top-3.5 end-3.5" />}
          >
            <HugeiconsIcon icon={Cancel01Icon} strokeWidth={2} />
            <span className="sr-only">Close</span>
          </DialogPrimitive.Close>
        )}
      </DialogPrimitive.Popup>
    </DialogPrimitive.Portal>
  )
}

const DialogHeader = part("div", "dialog-header", "flex flex-col gap-1 text-start")

/* Small uppercase step or context label above the title. */
const DialogEyebrow = part("p", "dialog-eyebrow", "text-caption tracking-wide text-muted-foreground uppercase")

/* A hairline divides the body from the actions. */
const DialogFooter = part(
  "div",
  "dialog-footer",
  "-mx-4 flex flex-col-reverse gap-2 border-t px-4 pt-3.5 sm:flex-row sm:items-center sm:justify-end"
)

const DialogTitle = part(DialogPrimitive.Title, "dialog-title", "font-display text-tab text-foreground")

const DialogDescription = part(DialogPrimitive.Description, "dialog-description", "text-body text-muted-foreground")

export {
  DIALOG_POPUP,
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogEyebrow,
  DialogFooter,
  DialogHeader,
  DialogOverlay,
  DialogTitle,
  DialogTrigger,
}
