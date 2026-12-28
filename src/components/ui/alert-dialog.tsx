"use client"

import * as React from "react"
import { AlertDialog as AlertDialogPrimitive } from "@base-ui/react/alert-dialog"

import { Button } from "@/components/ui/button"
import { DIALOG_POPUP, DialogDescription, DialogFooter, DialogHeader, DialogOverlay, DialogTitle } from "@/components/ui/dialog"
import { part } from "@/components/ui/part"
import { cn, type WithClassName } from "@/lib/utils"

const AlertDialog = AlertDialogPrimitive.Root

const AlertDialogTrigger = part(AlertDialogPrimitive.Trigger, "alert-dialog-trigger")

function AlertDialogContent({
  className,
  ...props
}: WithClassName<Omit<React.ComponentProps<typeof AlertDialogPrimitive.Popup>, "ref">>) {
  const popupRef = React.useRef<HTMLDivElement>(null)

  // Never fall back to the destructive action when the cancel control is unavailable.
  const focusCancel = React.useCallback(
    () =>
      popupRef.current?.querySelector<HTMLElement>(
        '[data-slot="alert-dialog-cancel"]:not(:disabled):not([aria-disabled="true"])'
      ) ?? popupRef.current,
    []
  )

  return (
    <AlertDialogPrimitive.Portal data-slot="alert-dialog-portal">
      <DialogOverlay data-slot="alert-dialog-overlay" />
      <AlertDialogPrimitive.Popup
        ref={popupRef}
        data-slot="alert-dialog-content"
        initialFocus={focusCancel}
        className={cn(DIALOG_POPUP, className)}
        {...props}
      />
    </AlertDialogPrimitive.Portal>
  )
}

/** What the dialog asks, and in `children` what the answer does. */
function AlertDialogHeader({ title, children }: { title: React.ReactNode; children: React.ReactNode }) {
  return (
    <DialogHeader data-slot="alert-dialog-header">
      <DialogTitle data-slot="alert-dialog-title">{title}</DialogTitle>
      <DialogDescription data-slot="alert-dialog-description">{children}</DialogDescription>
    </DialogHeader>
  )
}

/** The answers: a button named `cancel` that closes the dialog, and the action in `children`. */
function AlertDialogFooter({
  cancel = "Cancel",
  pending,
  children,
}: {
  cancel?: string
  /** The action runs, so the dialog has to stay: disables `cancel`. The action disables itself. */
  pending?: boolean
  children: React.ReactNode
}) {
  return (
    <DialogFooter data-slot="alert-dialog-footer">
      <AlertDialogPrimitive.Close data-slot="alert-dialog-cancel" disabled={pending} render={<Button variant="secondary" />}>
        {cancel}
      </AlertDialogPrimitive.Close>
      {children}
    </DialogFooter>
  )
}

// Consumers close explicitly after success, so pending or failed actions leave the dialog open.
function AlertDialogAction({ variant = "destructive", type = "button", ...props }: React.ComponentProps<typeof Button>) {
  return <Button data-slot="alert-dialog-action" variant={variant} type={type} {...props} />
}

export { AlertDialog, AlertDialogAction, AlertDialogContent, AlertDialogFooter, AlertDialogHeader, AlertDialogTrigger }
