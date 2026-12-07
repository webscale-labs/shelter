"use client"

import * as React from "react"
import ArrowUp02Icon from "@hugeicons/core-free-icons/ArrowUp02Icon"
import { HugeiconsIcon } from "@hugeicons/react"
import { motion } from "motion/react"

import { Highlight } from "@/components/ui/highlight"
import { usePrefersReducedMotion } from "@/lib/motion"
import { cn, duration } from "@/lib/utils"

const ease = [0.23, 1, 0.32, 1] as const

const TableContainerContext = React.createContext<React.RefObject<HTMLDivElement | null> | null>(null)

/* Body rows share one hover box that glides between them, behind the cells. */
function Table({ className, ...props }: React.ComponentProps<"table">) {
  const containerRef = React.useRef<HTMLDivElement>(null)

  return (
    <div
      ref={containerRef}
      data-slot="table-container"
      className="relative isolate w-full overflow-x-auto rounded-md border bg-card"
    >
      <Highlight
        itemSelector="[data-slot=table-body] > [data-slot=table-row]"
        className="rounded-none bg-secondary/50"
      />
      <TableContainerContext value={containerRef}>
        <table
          data-slot="table"
          className={cn("w-full caption-bottom border-collapse text-label", className)}
          {...props}
        />
      </TableContainerContext>
    </div>
  )
}

function TableHeader({ className, ...props }: React.ComponentProps<"thead">) {
  return (
    <thead
      data-slot="table-header"
      className={cn("bg-secondary [&_tr]:border-b", className)}
      {...props}
    />
  )
}

function TableBody({ className, ...props }: React.ComponentProps<"tbody">) {
  return (
    <tbody
      data-slot="table-body"
      className={cn("[&_tr:last-child]:border-0", className)}
      {...props}
    />
  )
}

function TableFooter({ className, ...props }: React.ComponentProps<"tfoot">) {
  return (
    <tfoot
      data-slot="table-footer"
      className={cn("border-t bg-secondary/50 font-bold [&>tr]:last:border-b-0", className)}
      {...props}
    />
  )
}

const rowClassName = "border-b transition-(--theme-color-properties) duration-base ease-out data-[state=selected]:bg-secondary"

function TableRow({ className, ...props }: React.ComponentProps<"tr">) {
  return <tr data-slot="table-row" className={cn(rowClassName, className)} {...props} />
}

/**
 * A body row that glides to its new place when the rows reorder, such as after a re-sort.
 * Key each row by a stable id. It only translates, so column widths never stretch.
 * Under reduced motion rows snap into place.
 */
function TableSortRow({
  className,
  onLayoutAnimationComplete,
  ...props
}: React.ComponentProps<typeof motion.tr>) {
  const reduceMotion = usePrefersReducedMotion()
  const containerRef = React.use(TableContainerContext)

  return (
    <motion.tr
      data-slot="table-row"
      layout={reduceMotion ? false : "position"}
      transition={{ layout: { duration: duration("slow"), ease } }}
      onLayoutAnimationComplete={() => {
        // A row that entered the pointer mid-glide leaves the hover box behind. A scroll event
        // makes the Highlight find the row under a resting pointer again, as after a real scroll.
        containerRef?.current?.dispatchEvent(new Event("scroll"))
        onLayoutAnimationComplete?.()
      }}
      className={cn(
        rowClassName,

        // Collapsed table borders stay put while a row moves. A gliding row keeps its border's
        // space but draws the divider as a cell shadow, which travels with it.
        "border-b-transparent *:shadow-[inset_0_-1px_0_var(--color-border)] last:*:shadow-none",
        className
      )}
      {...props}
    />
  )
}

function TableHead({ className, ...props }: React.ComponentProps<"th">) {
  return (
    <th
      data-slot="table-head"
      className={cn(
        "h-9 px-3 text-start align-middle text-caption font-normal whitespace-nowrap text-muted-foreground",
        "[&:has([role=checkbox])]:pe-0",
        className
      )}
      {...props}
    />
  )
}

type SortDirection = "asc" | "desc"

/**
 * A header cell whose label is a button that asks the consumer to sort by its column.
 * `direction` is the column's current sort, or null when another column sorts the rows.
 * `onSort` receives the direction a click should apply next.
 *
 * The arrow fades in when the column becomes sorted and flips in place when the direction
 * changes. `align="end"` aligns the cell to the inline end and puts the arrow before the label,
 * so the label lines up with end-aligned numbers.
 */
function TableSortHead({
  direction,
  onSort,
  align = "start",
  className,
  children,
  ...props
}: Omit<React.ComponentProps<"th">, "align"> & {
  direction: SortDirection | null
  onSort: (next: SortDirection) => void
  align?: "start" | "end"
}) {
  // The arrow keeps its last direction while it fades out, and snaps to the new one as it fades in.
  const [arrow, setArrow] = React.useState({ direction, shown: direction ?? "asc", entering: false })
  if (arrow.direction !== direction) {
    setArrow({
      direction,
      shown: direction ?? arrow.shown,
      entering: arrow.direction === null,
    })
  }

  const ariaSort = direction === "asc" ? "ascending" : direction === "desc" ? "descending" : "none"

  return (
    <TableHead
      aria-sort={ariaSort}
      className={cn(align === "end" && "text-end", className)}
      {...props}
    >
      <button
        type="button"
        data-slot="table-sort-button"
        data-sorted={direction !== null}
        onClick={() => onSort(direction === "asc" ? "desc" : "asc")}
        className={cn(
          "-mx-1.5 inline-flex h-6 items-center gap-1 rounded-sm px-1.5 select-none",
          "hover:text-foreground data-[sorted=true]:text-foreground",
          "focus-ring outline-transparent focus-visible:outline-ring",
          "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
          align === "end" && "flex-row-reverse"
        )}
      >
        {children}
        <HugeiconsIcon
          icon={ArrowUp02Icon}
          aria-hidden
          data-slot="table-sort-icon"
          strokeWidth={2}
          className={cn(
            "size-3 shrink-0 ease-out",
            arrow.shown === "desc" && "rotate-180",
            direction === null
              ? "opacity-0 transition-[opacity,var(--theme-color-properties)] duration-fast"
              : arrow.entering
                ? "transition-[opacity,var(--theme-color-properties)] duration-base"
                : "transition-[opacity,rotate,var(--theme-color-properties)] duration-base"
          )}
        />
      </button>
    </TableHead>
  )
}

function TableCell({ className, ...props }: React.ComponentProps<"td">) {
  return (
    <td
      data-slot="table-cell"
      className={cn(
        "h-10 px-3 align-middle whitespace-nowrap",
        "[&:has([role=checkbox])]:pe-0",
        className
      )}
      {...props}
    />
  )
}

function TableCaption({ className, ...props }: React.ComponentProps<"caption">) {
  return (
    <caption
      data-slot="table-caption"
      className={cn("border-t px-3 py-2 text-start text-caption text-muted-foreground", className)}
      {...props}
    />
  )
}

export {
  Table,
  TableHeader,
  TableBody,
  TableFooter,
  TableHead,
  TableSortHead,
  TableRow,
  TableSortRow,
  TableCell,
  TableCaption,
  type SortDirection,
}
