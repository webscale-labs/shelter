import * as React from "react"
import { cva, type VariantProps } from "class-variance-authority"

import { part } from "@/components/ui/part"
import { cn } from "@/lib/utils"

const Empty = part(
  "div",
  "empty",
  "flex min-w-0 flex-1 flex-col items-center justify-center gap-5 rounded-md border-dashed p-8 text-center text-balance"
)

const EmptyHeader = part("div", "empty-header", "flex max-w-sm flex-col items-center gap-1 text-center")

const emptyMediaVariants = cva(
  "mb-2 flex shrink-0 items-center justify-center [&_svg]:pointer-events-none [&_svg]:shrink-0",
  {
    variants: {
      variant: {
        default: "bg-transparent",
        icon: "size-10 rounded-md border bg-secondary text-foreground [&_svg:not([class*='size-'])]:size-5",
      },
    },
    defaultVariants: {
      variant: "default",
    },
  }
)

function EmptyMedia({
  className,
  variant = "default",
  ...props
}: React.ComponentProps<"div"> & VariantProps<typeof emptyMediaVariants>) {
  return (
    <div
      data-slot="empty-media"
      data-variant={variant}
      className={cn(emptyMediaVariants({ variant }), className)}
      {...props}
    />
  )
}

const EmptyTitle = part("div", "empty-title", "font-display text-tab text-foreground")

const EmptyDescription = part(
  "p",
  "empty-description",
  "text-label text-muted-foreground",
  "[&>a]:text-accent [&>a]:underline [&>a]:decoration-accent/40 [&>a]:underline-offset-4"
)

const EmptyContent = part(
  "div",
  "empty-content",
  "flex w-full max-w-sm min-w-0 flex-col items-center gap-3 text-label text-balance"
)

export { Empty, EmptyHeader, EmptyMedia, EmptyTitle, EmptyDescription, EmptyContent }
