"use client"

import * as React from "react"
import { AlertDialog as AlertDialogPrimitive } from "@base-ui/react/alert-dialog"

import { Button } from "@/components/ui/button"
import { cn } from "@/lib/utils"

type AlertDialogActions = AlertDialogPrimitive.Root.Actions

function AlertDialog<Payload = unknown>(props: AlertDialogPrimitive.Root.Props<Payload>) {
  return <AlertDialogPrimitive.Root {...props} />
}

function AlertDialogTrigger({ ...props }: React.ComponentProps<typeof AlertDialogPrimitive.Trigger>) {
  return <AlertDialogPrimitive.Trigger data-slot="alert-dialog-trigger" {...props} />
}

function AlertDialogPortal({ ...props }: React.ComponentProps<typeof AlertDialogPrimitive.Portal>) {
  return <AlertDialogPrimitive.Portal data-slot="alert-dialog-portal" {...props} />
}

function AlertDialogOverlay({
  className,
  ...props
}: Omit<React.ComponentProps<typeof AlertDialogPrimitive.Backdrop>, "className"> & {
  className?: string
}) {
  return (
    <AlertDialogPrimitive.Backdrop
      data-slot="alert-dialog-overlay"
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

function AlertDialogContent({
  className,
  overlayClassName,
  children,
  initialFocus,
  ref,
  ...props
}: Omit<React.ComponentProps<typeof AlertDialogPrimitive.Popup>, "className"> & {
  className?: string
  overlayClassName?: string
}) {
  const popupRef = React.useRef<HTMLDivElement>(null)
  const setPopupRef = React.useCallback(
    (node: HTMLDivElement | null) => {
      popupRef.current = node
      if (typeof ref === "function") return ref(node)
      if (ref) ref.current = node
    },
    [ref]
  )

  // Never fall back to the destructive action when the cancel control is unavailable.
  const focusCancel = React.useCallback(
    () =>
      popupRef.current?.querySelector<HTMLElement>(
        '[data-slot="alert-dialog-cancel"]:not(:disabled):not([aria-disabled="true"])'
      ) ?? popupRef.current,
    []
  )

  return (
    <AlertDialogPortal>
      <AlertDialogOverlay className={overlayClassName} />
      <AlertDialogPrimitive.Popup
        ref={setPopupRef}
        data-slot="alert-dialog-content"
        initialFocus={initialFocus ?? focusCancel}
        className={cn(
          "fixed top-1/2 left-1/2 z-50 grid w-full max-w-[calc(100%-2rem)] -translate-x-1/2 -translate-y-1/2 gap-3.5 sm:max-w-[420px]",
          "rounded-lg border bg-popover p-4 text-label text-popover-foreground shadow-floating outline-hidden",
          "transition-[opacity,transform,scale,var(--theme-color-properties)] duration-slow ease-out",
          "data-starting-style:opacity-0 data-starting-style:[transform:translateY(0.5rem)_scale(0.97)]",
          "data-ending-style:opacity-0 data-ending-style:[transform:scale(0.97)] data-ending-style:duration-base",
          "data-nested-dialog-open:[scale:pow(0.97,var(--nested-dialogs))]",
          "after:pointer-events-none after:absolute after:inset-0 after:rounded-[inherit] after:bg-plum-950/8 after:opacity-0",
          "after:transition-[opacity,var(--theme-color-properties)] after:duration-slow after:ease-out data-nested-dialog-open:after:opacity-100",
          className
        )}
        {...props}
      >
        {children}
      </AlertDialogPrimitive.Popup>
    </AlertDialogPortal>
  )
}

function AlertDialogHeader({ className, ...props }: React.ComponentProps<"div">) {
  return <div data-slot="alert-dialog-header" className={cn("flex flex-col gap-1 text-start", className)} {...props} />
}

function AlertDialogFooter({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="alert-dialog-footer"
      className={cn(
        "-mx-4 flex flex-col-reverse gap-2 border-t px-4 pt-3.5 sm:flex-row sm:items-center sm:justify-end",
        className
      )}
      {...props}
    />
  )
}

function AlertDialogTitle({
  className,
  ...props
}: Omit<React.ComponentProps<typeof AlertDialogPrimitive.Title>, "className"> & {
  className?: string
}) {
  return (
    <AlertDialogPrimitive.Title
      data-slot="alert-dialog-title"
      className={cn("font-display text-tab text-foreground", className)}
      {...props}
    />
  )
}

function AlertDialogDescription({
  className,
  ...props
}: Omit<React.ComponentProps<typeof AlertDialogPrimitive.Description>, "className"> & {
  className?: string
}) {
  return (
    <AlertDialogPrimitive.Description
      data-slot="alert-dialog-description"
      className={cn("text-body text-muted-foreground", className)}
      {...props}
    />
  )
}

// Consumers close explicitly after success, so pending or failed actions leave the dialog open.
function AlertDialogAction({ variant = "destructive", type = "button", ...props }: React.ComponentProps<typeof Button>) {
  return <Button data-slot="alert-dialog-action" variant={variant} type={type} {...props} />
}

function AlertDialogCancel({ render, ...props }: React.ComponentProps<typeof AlertDialogPrimitive.Close>) {
  return (
    <AlertDialogPrimitive.Close
      data-slot="alert-dialog-cancel"
      render={render ?? <Button variant="secondary" />}
      {...props}
    />
  )
}

export {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogOverlay,
  AlertDialogPortal,
  AlertDialogTitle,
  AlertDialogTrigger,
  type AlertDialogActions,
}
