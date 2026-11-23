"use client"

import * as React from "react"
import { Dialog as DialogPrimitive } from "@base-ui/react/dialog"
import Cancel01Icon from "@hugeicons/core-free-icons/Cancel01Icon"
import { HugeiconsIcon } from "@hugeicons/react"

import { Button } from "@/components/ui/button"
import { cn, durationMs } from "@/lib/utils"

/* Matches the `--ease-out` token for the Web Animations API. */
const EASE_OUT = "cubic-bezier(0.23, 1, 0.32, 1)"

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
    const reduceMotion = window.matchMedia("(prefers-reduced-motion: reduce)").matches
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

function DialogTrigger({ ...props }: React.ComponentProps<typeof DialogPrimitive.Trigger>) {
  return <DialogPrimitive.Trigger data-slot="dialog-trigger" {...props} />
}

function DialogPortal({ ...props }: React.ComponentProps<typeof DialogPrimitive.Portal>) {
  return <DialogPrimitive.Portal data-slot="dialog-portal" {...props} />
}

function DialogClose({ ...props }: React.ComponentProps<typeof DialogPrimitive.Close>) {
  return <DialogPrimitive.Close data-slot="dialog-close" {...props} />
}

function DialogOverlay({
  className,
  ...props
}: Omit<React.ComponentProps<typeof DialogPrimitive.Backdrop>, "className"> & {
  className?: string
}) {
  return (
    <DialogPrimitive.Backdrop
      data-slot="dialog-overlay"
      className={cn(
        "fixed inset-0 z-50 bg-plum-950/20 supports-backdrop-filter:backdrop-blur-[1px]",
        "transition-[opacity,var(--theme-color-properties)] duration-slow ease-out",
        "data-starting-style:opacity-0",
        "data-ending-style:opacity-0 data-ending-style:duration-base",
        className
      )}
      {...props}
    />
  )
}

/*
 * The slide and zoom live in `transform` so they compose with the centering `translate`
 * (callers such as CommandDialog override that translate without losing the motion).
 * While a nested dialog is open, the popup recedes with `scale`, 0.97 per open level, and
 * its `::after` layer tints it. The refused-dismiss pulse animates `scale` too.
 */
function DialogContent({
  className,
  overlayClassName,
  children,
  showCloseButton = true,
  ref,
  ...props
}: Omit<React.ComponentProps<typeof DialogPrimitive.Popup>, "className"> & {
  className?: string
  overlayClassName?: string
  showCloseButton?: boolean
}) {
  const popupRef = React.useContext(DialogPopupRefContext)
  const setPopupRef = React.useCallback(
    (node: HTMLDivElement | null) => {
      if (popupRef) popupRef.current = node
      if (typeof ref === "function") ref(node)
      else if (ref) ref.current = node
    },
    [popupRef, ref]
  )

  return (
    <DialogPortal>
      <DialogOverlay className={overlayClassName} />
      <DialogPrimitive.Popup
        ref={setPopupRef}
        data-slot="dialog-content"
        className={cn(
          "fixed top-1/2 left-1/2 z-50 grid w-full max-w-[calc(100%-2rem)] -translate-x-1/2 -translate-y-1/2 gap-3.5 sm:max-w-[420px]",
          "rounded-lg border bg-popover p-4 text-label text-popover-foreground shadow-floating outline-hidden",
          "transition-[opacity,transform,scale,var(--theme-color-properties)] duration-slow ease-out",
          "data-starting-style:opacity-0 data-starting-style:[transform:translateY(0.5rem)_scale(0.97)]",
          "data-ending-style:opacity-0 data-ending-style:[transform:scale(0.97)] data-ending-style:duration-base",
          "data-nested-dialog-open:[scale:pow(0.97,var(--nested-dialogs))]",
          "after:pointer-events-none after:absolute after:inset-0 after:rounded-[inherit] after:bg-plum-950/8 after:opacity-0",
          "after:transition-[opacity,var(--theme-color-properties)] after:duration-slow after:ease-out data-nested-dialog-open:after:opacity-100",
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
    </DialogPortal>
  )
}

function DialogHeader({ className, ...props }: React.ComponentProps<"div">) {
  return <div data-slot="dialog-header" className={cn("flex flex-col gap-1 text-start", className)} {...props} />
}

/* Small uppercase step or context label above the title. */
function DialogEyebrow({ className, ...props }: React.ComponentProps<"p">) {
  return (
    <p
      data-slot="dialog-eyebrow"
      className={cn("text-caption tracking-wide text-muted-foreground uppercase", className)}
      {...props}
    />
  )
}

/* A hairline divides the body from the actions. */
function DialogFooter({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="dialog-footer"
      className={cn(
        "-mx-4 flex flex-col-reverse gap-2 border-t px-4 pt-3.5 sm:flex-row sm:items-center sm:justify-end",
        className
      )}
      {...props}
    />
  )
}

function DialogTitle({
  className,
  ...props
}: Omit<React.ComponentProps<typeof DialogPrimitive.Title>, "className"> & {
  className?: string
}) {
  return (
    <DialogPrimitive.Title
      data-slot="dialog-title"
      className={cn("font-display text-tab text-foreground", className)}
      {...props}
    />
  )
}

function DialogDescription({
  className,
  ...props
}: Omit<React.ComponentProps<typeof DialogPrimitive.Description>, "className"> & {
  className?: string
}) {
  return (
    <DialogPrimitive.Description
      data-slot="dialog-description"
      className={cn("text-body text-muted-foreground", className)}
      {...props}
    />
  )
}

export {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogEyebrow,
  DialogFooter,
  DialogHeader,
  DialogOverlay,
  DialogPortal,
  DialogTitle,
  DialogTrigger,
}
