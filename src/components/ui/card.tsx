import * as React from "react"
import { cva, type VariantProps } from "class-variance-authority"

import { part } from "@/components/ui/part"
import { cn } from "@/lib/utils"

const cardVariants = cva(
  "group/card flex flex-col gap-2 rounded-md border p-3.5 text-label text-card-foreground",
  {
    variants: {
      surface: {
        default: "bg-card",
        muted: "bg-card-muted",
      },
    },
    defaultVariants: {
      surface: "default",
    },
  }
)

function Card({
  className,
  surface,
  size = "default",
  ...props
}: React.ComponentProps<"div"> &
  VariantProps<typeof cardVariants> & {
    size?: "default" | "sm"
  }) {
  return (
    <div
      data-slot="card"
      data-surface={surface}
      data-size={size}
      className={cn(cardVariants({ surface }), className)}
      {...props}
    />
  )
}

const CardHeader = part(
  "div",
  "card-header",
  "@container/card-header grid auto-rows-min grid-rows-[auto_auto] items-start gap-0.5",
  "has-data-[slot=card-action]:grid-cols-[1fr_auto] has-data-[slot=card-action]:gap-x-3"
)

const CardTitle = part(
  "div",
  "card-title",
  "font-display text-tab text-foreground",
  "group-data-[size=sm]/card:font-sans group-data-[size=sm]/card:text-label group-data-[size=sm]/card:font-bold"
)

const CardDescription = part("div", "card-description", "text-caption text-muted-foreground")

const CardContent = part("div", "card-content", "min-w-0")

export { Card, CardHeader, CardTitle, CardDescription, CardContent }
