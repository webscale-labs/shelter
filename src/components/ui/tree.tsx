"use client"

import * as React from "react"
import { useRender } from "@base-ui/react/use-render"
import ArrowRight01Icon from "@hugeicons/core-free-icons/ArrowRight01Icon"
import { HugeiconsIcon } from "@hugeicons/react"

import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import { Highlight } from "@/components/ui/highlight"
import { MiddleTruncate } from "@/components/ui/middle-truncate"
import { extensionLength } from "@/lib/text-layout"
import { cn } from "@/lib/utils"

const treeRowClassName = cn(
  "flex h-7 w-full min-w-0 items-center gap-1.5 rounded-sm px-2 text-start text-label text-foreground select-none",
  "focus-ring outline-transparent focus-visible:outline-ring",
  "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
  "data-[active=true]:bg-secondary-hover data-[active=true]:font-bold",
  "disabled:pointer-events-none disabled:text-disabled-foreground aria-disabled:pointer-events-none aria-disabled:text-disabled-foreground",
  "[&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg]:text-muted-foreground [&_svg:not([class*='size-'])]:size-4"
)

const ROW_SELECTOR = "[data-tree-row]"

// Rows of a closing folder stay mounted until its exit transition ends.
const HIDDEN_ROW_SELECTOR =
  '[data-slot="tree-folder-content"]:is([data-closed], [data-ending-style]) [data-tree-row]'

/* A text label shortens from the middle and keeps a file extension. Other content cuts at the end. */
function TreeLabel({ active, children }: { active?: boolean; children: React.ReactNode }) {
  if (typeof children !== "string") return <span className="min-w-0 flex-1 truncate">{children}</span>
  return (
    <MiddleTruncate keepEnd={extensionLength(children)} styleKey={active} className="flex-1">
      {children}
    </MiddleTruncate>
  )
}

function Tree({ className, onKeyDown, children, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="tree"
      className={cn("relative isolate flex flex-col gap-px", className)}
      onKeyDown={(event) => {
        onKeyDown?.(event)
        const target = event.target as HTMLElement
        if (event.defaultPrevented || !target.matches(ROW_SELECTOR)) return

        const rows = Array.from(
          event.currentTarget.querySelectorAll<HTMLElement>(ROW_SELECTOR)
        ).filter((row) => !row.matches(HIDDEN_ROW_SELECTOR))
        const index = rows.indexOf(target)
        const next = (
          {
            ArrowDown: rows[index + 1],
            ArrowUp: rows[index - 1],
            Home: rows[0],
            End: rows[rows.length - 1],
          } as Record<string, HTMLElement | undefined>
        )[event.key]
        if (!next) return

        event.preventDefault()
        next.focus()
      }}
      {...props}
    >
      <Highlight itemSelector="[data-tree-row]:not(:disabled):not([aria-disabled=true])" />
      {children}
    </div>
  )
}

function TreeFolder({
  className,
  label,
  icon,
  trailing,
  defaultOpen = false,
  open: openProp,
  onOpenChange,
  children,
  ...props
}: Omit<React.ComponentProps<typeof Collapsible>, "className" | "onOpenChange"> & {
  className?: string
  onOpenChange?: (open: boolean) => void
  label: React.ReactNode
  icon?: React.ReactNode
  trailing?: React.ReactNode
}) {
  const [uncontrolledOpen, setUncontrolledOpen] = React.useState(defaultOpen)
  const open = openProp ?? uncontrolledOpen
  const triggerRef = React.useRef<HTMLButtonElement>(null)
  const contentRef = React.useRef<HTMLDivElement>(null)

  const setOpen = (next: boolean) => {
    if (openProp === undefined) setUncontrolledOpen(next)
    onOpenChange?.(next)
  }

  return (
    <Collapsible
      data-slot="tree-folder"
      open={open}
      onOpenChange={setOpen}
      className={cn("flex flex-col gap-px", className)}
      {...props}
    >
      <CollapsibleTrigger
        ref={triggerRef}
        data-slot="tree-folder-trigger"
        data-tree-row=""
        className={cn(treeRowClassName, "group/tree-folder")}
        onKeyDown={(event) => {
          // → opens and enters a folder in left-to-right text, ← in right-to-left; the other closes it.
          const rtl = getComputedStyle(event.currentTarget).direction === "rtl"
          if (event.key === (rtl ? "ArrowLeft" : "ArrowRight")) {
            event.preventDefault()
            if (!open) setOpen(true)
            else contentRef.current?.querySelector<HTMLElement>(ROW_SELECTOR)?.focus()
          } else if (event.key === (rtl ? "ArrowRight" : "ArrowLeft") && open) {
            event.preventDefault()
            setOpen(false)
          }
        }}
      >
        {/* The chevron points along the reading direction and turns down to open. */}
        <HugeiconsIcon
          icon={ArrowRight01Icon}
          strokeWidth={2}
          className="transition-[transform,translate,scale,rotate,var(--theme-color-properties)] duration-base ease-out group-data-panel-open/tree-folder:rotate-90 rtl:-scale-x-100 rtl:group-data-panel-open/tree-folder:-rotate-90"
        />
        {icon}
        <TreeLabel>{label}</TreeLabel>
        {trailing && <TreeTrailing>{trailing}</TreeTrailing>}
      </CollapsibleTrigger>
      <CollapsibleContent
        ref={contentRef}
        data-slot="tree-folder-content"

        // The outward arrow inside a folder walks focus back up to its trigger.
        onKeyDown={(event) => {
          const outward = getComputedStyle(event.currentTarget).direction === "rtl" ? "ArrowRight" : "ArrowLeft"
          if (event.key !== outward || event.defaultPrevented) return
          event.preventDefault()
          triggerRef.current?.focus()
        }}
      >
        <div className="ms-4 flex flex-col gap-px border-s pt-px">{children}</div>
      </CollapsibleContent>
    </Collapsible>
  )
}

function TreeItem({
  className,
  render,
  active = false,
  icon,
  trailing,
  children,
  ...props
}: useRender.ComponentProps<"button"> & {
  active?: boolean
  icon?: React.ReactNode
  trailing?: React.ReactNode
}) {
  return useRender({
    defaultTagName: "button",
    render,
    props: {
      "data-slot": "tree-item",
      "data-tree-row": "",
      "data-active": active,
      "aria-current": active ? "page" : undefined,
      type: render ? undefined : "button",
      className: cn(treeRowClassName, "ps-[30px]", className),
      ...props,
      children: (
        <>
          {icon}
          <TreeLabel active={active}>{children}</TreeLabel>
          {trailing && <TreeTrailing>{trailing}</TreeTrailing>}
        </>
      ),
    },
  })
}

function TreeTrailing({ className, ...props }: React.ComponentProps<"span">) {
  return (
    <span
      data-slot="tree-item-trailing"
      className={cn(
        "ms-auto flex shrink-0 items-center gap-1.5 ps-2 text-caption font-normal text-muted-foreground tabular-nums",
        className
      )}
      {...props}
    />
  )
}

export { Tree, TreeFolder, TreeItem }
