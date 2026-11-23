import * as React from "react"
import { cva, type VariantProps } from "class-variance-authority"

import { Highlight } from "@/components/ui/highlight"
import { cn } from "@/lib/utils"

/*
 * Loose buttons that act as one toolbar. Ghost buttons drop their own hover
 * and share one box that glides between them. Pass `variant="ghost"` on each
 * button; the Button default is primary, which keeps its own fill.
 */
const buttonGroupVariants = cva(
  [
    "group/button-group relative isolate flex w-fit gap-0.5",
    "*:data-[variant=ghost]:hover:bg-transparent",
  ],
  {
    variants: {
      orientation: {
        horizontal: "items-center",
        vertical: "flex-col items-stretch *:data-[slot=button]:justify-start",
      },
    },
    defaultVariants: {
      orientation: "horizontal",
    },
  }
)

function ButtonGroup({
  className,
  orientation = "horizontal",
  children,
  ...props
}: React.ComponentProps<"div"> & VariantProps<typeof buttonGroupVariants>) {
  return (
    <div
      role="group"
      data-slot="button-group"
      data-orientation={orientation}
      className={cn(buttonGroupVariants({ orientation }), className)}
      {...props}
    >
      <Highlight itemSelector="[data-slot=button]:not(:disabled)" className="rounded-sm bg-secondary" />
      {children}
    </div>
  )
}

/* Runs across the group: a short upright line in a row, a short flat line in a column. */
function ButtonGroupSeparator({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      aria-hidden
      data-slot="button-group-separator"
      className={cn(
        "shrink-0 self-center bg-border",
        "mx-1 h-4 w-px",
        "group-data-[orientation=vertical]/button-group:mx-0 group-data-[orientation=vertical]/button-group:my-1",
        "group-data-[orientation=vertical]/button-group:h-px group-data-[orientation=vertical]/button-group:w-auto",
        "group-data-[orientation=vertical]/button-group:self-stretch",
        className
      )}
      {...props}
    />
  )
}

export { ButtonGroup, ButtonGroupSeparator, buttonGroupVariants }
