import * as React from "react"
import Loading03Icon from "@hugeicons/core-free-icons/Loading03Icon"
import { HugeiconsIcon } from "@hugeicons/react"

import { cn } from "@/lib/utils"

/* Decorative: the control or toast that shows it announces the loading. */
function Spinner({
  className,
  ...props
}: Omit<React.ComponentProps<typeof HugeiconsIcon>, "icon">) {
  return (
    <HugeiconsIcon
      icon={Loading03Icon}
      strokeWidth={2}
      aria-hidden
      data-slot="spinner"
      className={cn("shrink-0 animate-spin", className)}
      {...props}
    />
  )
}

export { Spinner }
