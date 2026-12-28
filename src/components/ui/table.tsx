"use client"

import type * as React from "react"

import { Highlight } from "@/components/ui/highlight"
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

function TableRow({ className, ...props }: React.ComponentProps<"tr">) {
  return (
    <tr
      data-slot="table-row"
      className={cn(
        "border-b transition-(--theme-color-properties) duration-base ease-out data-[state=selected]:bg-secondary",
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

export { Table, TableHeader, TableBody, TableHead, TableRow, TableCell }
