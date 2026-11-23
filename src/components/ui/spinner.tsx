import * as React from "react"
import Loading03Icon from "@hugeicons/core-free-icons/Loading03Icon"
import { HugeiconsIcon } from "@hugeicons/react"

import { cn } from "@/lib/utils"

function Spinner({
  className,
  ...props
}: Omit<React.ComponentProps<typeof HugeiconsIcon>, "icon">) {
  return (
    <HugeiconsIcon
      icon={Loading03Icon}
      strokeWidth={2}
      role="status"
      aria-label="Loading"
      data-slot="spinner"
      className={cn("size-4 shrink-0 animate-spin", className)}
      {...props}
    />
  )
}

export { Spinner }
