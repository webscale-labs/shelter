"use client"

import * as React from "react"
import Search01Icon from "@hugeicons/core-free-icons/Search01Icon"
import { HugeiconsIcon } from "@hugeicons/react"
import { Command as CommandPrimitive } from "cmdk"

import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Highlight } from "@/components/ui/highlight"
import { cn } from "@/lib/utils"

/* Plain <kbd> children of the input row and footer pick up key styling. */
const kbdChildren =
  "[&_kbd]:inline-flex [&_kbd]:h-4.5 [&_kbd]:min-w-4.5 [&_kbd]:items-center [&_kbd]:justify-center [&_kbd]:rounded-sm [&_kbd]:border [&_kbd]:bg-background [&_kbd]:px-1 [&_kbd]:font-sans [&_kbd]:text-caption [&_kbd]:text-muted-foreground"

function Command({ className, ...props }: React.ComponentProps<typeof CommandPrimitive>) {
  return (
    <CommandPrimitive
      data-slot="command"
      className={cn(
        "flex size-full flex-col overflow-hidden rounded-md bg-popover text-label text-popover-foreground",
        className
      )}
      {...props}
    />
  )
}

/*
 * People open the palette constantly, so it appears in the fast token with a slight zoom
 * and closes at once.
 */
function CommandDialog({
  title = "Command palette",
  description = "Search for a project, revset, or command.",
  children,
  className,
  showCloseButton = false,
  filter,
  ...props
}: Omit<React.ComponentProps<typeof Dialog>, "children"> & {
  children?: React.ReactNode
  title?: string
  description?: string
  className?: string
  showCloseButton?: boolean
  filter?: React.ComponentProps<typeof Command>["filter"]
}) {
  return (
    <Dialog {...props}>
      <DialogContent
        showCloseButton={showCloseButton}
        overlayClassName="duration-fast data-ending-style:duration-0"
        className={cn(
          "top-[12vh] translate-y-0 gap-0 overflow-hidden p-0 sm:max-w-[640px]",
          "duration-fast data-starting-style:[transform:scale(0.98)] data-ending-style:duration-0",
          className
        )}
      >
        <DialogHeader className="sr-only">
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription>{description}</DialogDescription>
        </DialogHeader>
        <Command className="rounded-none" filter={filter}>{children}</Command>
      </DialogContent>
    </Dialog>
  )
}

/* Children render after the input: scope chips, an `esc` hint. */
function CommandInput({ className, children, ...props }: React.ComponentProps<typeof CommandPrimitive.Input>) {
  return (
    <div
      data-slot="command-input-wrapper"
      className={cn("flex h-11 shrink-0 items-center gap-2 border-b px-3", kbdChildren)}
    >
      <HugeiconsIcon icon={Search01Icon} strokeWidth={2} className="size-4 shrink-0 text-muted-foreground" />
      <CommandPrimitive.Input
        data-slot="command-input"
        className={cn(
          "h-full min-w-0 flex-1 bg-transparent text-body text-foreground outline-hidden placeholder:text-muted-foreground",
          "disabled:pointer-events-none disabled:text-disabled-foreground",
          className
        )}
        {...props}
      />
      {children}
    </div>
  )
}

/*
 * cmdk measures its content into --cmdk-list-height; the list eases to it as results filter.
 * Children render inside cmdk's sizer div, so the sizer hosts the Highlight box.
 * The list fades whichever edge hides rows.
 */
function CommandList({ className, children, ...props }: React.ComponentProps<typeof CommandPrimitive.List>) {
  return (
    <CommandPrimitive.List
      data-slot="command-list"
      className={cn(
        "h-(--cmdk-list-height) max-h-88 overflow-x-hidden overflow-y-auto overscroll-contain outline-hidden scrollbar-thin scroll-fade-y",
        "[&_[cmdk-list-sizer]]:relative [&_[cmdk-list-sizer]]:isolate",
        "transition-[height,var(--theme-color-properties)] duration-base ease-out",
        className
      )}
      {...props}
    >
      {children}
      <Highlight itemSelector="[cmdk-item]" activeSelector="[cmdk-item][data-selected=true]" />
    </CommandPrimitive.List>
  )
}

/* Rises in alongside the list's height change, so the message lands as the list settles. */
function CommandEmpty({ className, ...props }: React.ComponentProps<typeof CommandPrimitive.Empty>) {
  return (
    <CommandPrimitive.Empty
      data-slot="command-empty"
      className={cn(
        "py-8 text-center text-label text-muted-foreground",
        "[animation:dogwoman-rise-in_var(--duration-base)_var(--ease-out)_both]",
        className
      )}
      {...props}
    />
  )
}

function CommandGroup({ className, ...props }: React.ComponentProps<typeof CommandPrimitive.Group>) {
  return (
    <CommandPrimitive.Group
      data-slot="command-group"
      className={cn(
        "overflow-hidden p-1 text-foreground",
        "**:[[cmdk-group-heading]]:px-2 **:[[cmdk-group-heading]]:pt-1.5 **:[[cmdk-group-heading]]:pb-1",
        "**:[[cmdk-group-heading]]:text-caption **:[[cmdk-group-heading]]:tracking-wide **:[[cmdk-group-heading]]:text-muted-foreground **:[[cmdk-group-heading]]:uppercase",
        className
      )}
      {...props}
    />
  )
}

function CommandSeparator({ className, ...props }: React.ComponentProps<typeof CommandPrimitive.Separator>) {
  return (
    <CommandPrimitive.Separator
      data-slot="command-separator"
      className={cn("h-px bg-border", className)}
      {...props}
    />
  )
}

function CommandItem({ className, ...props }: React.ComponentProps<typeof CommandPrimitive.Item>) {
  return (
    <CommandPrimitive.Item
      data-slot="command-item"
      className={cn(
        "group/command-item relative flex h-8 cursor-default items-center gap-2 rounded-sm px-2 text-label outline-hidden select-none",
        "data-[disabled=true]:pointer-events-none data-[disabled=true]:text-disabled-foreground",
        "[&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4 [&_svg:not([class*='text-'])]:text-muted-foreground",
        "data-[selected=true]:[&_svg:not([class*='text-'])]:text-foreground",
        className
      )}
      {...props}
    />
  )
}

function CommandShortcut({ className, ...props }: React.ComponentProps<"span">) {
  return (
    <span
      data-slot="command-shortcut"
      className={cn("ms-auto ps-4 text-caption tracking-widest text-muted-foreground", className)}
      {...props}
    />
  )
}

/* Hint bar under the list. */
function CommandFooter({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="command-footer"
      className={cn(
        "flex h-9 shrink-0 items-center gap-4 border-t bg-card-muted px-3 text-caption text-muted-foreground",
        kbdChildren,
        className
      )}
      {...props}
    />
  )
}

export {
  Command,
  CommandDialog,
  CommandInput,
  CommandList,
  CommandEmpty,
  CommandGroup,
  CommandItem,
  CommandShortcut,
  CommandSeparator,
  CommandFooter,
}
