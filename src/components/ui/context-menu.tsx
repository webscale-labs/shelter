"use client"

import * as React from "react"
import { ContextMenu as ContextMenuPrimitive } from "@base-ui/react/context-menu"

import { DropdownMenuPopup } from "@/components/ui/dropdown-menu"
import { cn } from "@/lib/utils"

/**
 * A right-click menu. Its popup opens at the pointer and looks like DropdownMenuContent.
 * Fill it with the DropdownMenu item, group, separator and submenu parts; Base UI's context
 * menu shares them with the dropdown menu.
 */
function ContextMenu({ ...props }: React.ComponentProps<typeof ContextMenuPrimitive.Root>) {
  return <ContextMenuPrimitive.Root {...props} />
}

function ContextMenuTrigger({
  className,
  ...props
}: Omit<React.ComponentProps<typeof ContextMenuPrimitive.Trigger>, "className"> & { className?: string }) {
  return (
    <ContextMenuPrimitive.Trigger
      data-slot="context-menu-trigger"
      className={cn("select-none", className)}
      {...props}
    />
  )
}

function ContextMenuContent(props: React.ComponentProps<typeof DropdownMenuPopup>) {
  return <DropdownMenuPopup data-slot="context-menu-content" {...props} />
}

export { ContextMenu, ContextMenuTrigger, ContextMenuContent }
