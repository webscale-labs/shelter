"use client"

import type * as React from "react"

import { Highlight } from "@/components/ui/highlight"
import { part } from "@/components/ui/part"
import { cn } from "@/lib/utils"

/* Body rows share one hover box that glides between them, behind the cells. */
function Table({ className, ...props }: React.ComponentProps<"table">) {
  return (
    <div
      data-slot="table-container"
      className="relative isolate w-full overflow-x-auto rounded-md border bg-card"
    >
      <Highlight
        itemSelector="[data-slot=table-body] > [data-slot=table-row]"
        className="rounded-none bg-secondary/50"
      />
      <table
        data-slot="table"
        className={cn("w-full caption-bottom border-collapse text-label", className)}
        {...props}
      />
    </div>
  )
}

const TableHeader = part("thead", "table-header", "bg-secondary [&_tr]:border-b")

const TableBody = part("tbody", "table-body", "[&_tr:last-child]:border-0")

const TableRow = part(
  "tr",
  "table-row",
  "border-b transition-(--theme-color-properties) duration-base ease-out data-[state=selected]:bg-secondary"
)

const TableHead = part(
  "th",
  "table-head",
  "h-9 px-3 text-start align-middle text-caption font-normal whitespace-nowrap text-muted-foreground",
  "[&:has([role=checkbox])]:pe-0"
)

const TableCell = part("td", "table-cell", "h-10 px-3 align-middle whitespace-nowrap", "[&:has([role=checkbox])]:pe-0")

export { Table, TableHeader, TableBody, TableHead, TableRow, TableCell }
