"use client"

import * as React from "react"
import Alert02Icon from "@hugeicons/core-free-icons/Alert02Icon"
import { HugeiconsIcon } from "@hugeicons/react"

import { cn } from "@/lib/utils"
import { Label } from "@/components/ui/label"

/* Rows space with margins rather than a row gap, so a closed FieldError takes no space. */
function Field({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      role="group"
      data-slot="field"
      className={cn(
        "group/field grid w-full grid-cols-1 items-baseline",
        "[&>*:not(:first-child,[data-slot=field-error])]:mt-1.5",
        className
      )}
      {...props}
    />
  )
}

function FieldLabel({ className, ...props }: React.ComponentProps<typeof Label>) {
  return (
    <Label
      data-slot="field-label"
      className={cn(
        "w-fit group-data-[disabled=true]/field:pointer-events-none group-data-[disabled=true]/field:text-disabled-foreground",
        className
      )}
      {...props}
    />
  )
}

function FieldDescription({ className, ...props }: React.ComponentProps<"p">) {
  return (
    <p
      data-slot="field-description"
      className={cn(
        "font-sans text-caption text-pretty text-muted-foreground",
        "[&_a]:text-accent [&_a]:underline-offset-4 [&_a]:decoration-accent/40 [&_a:hover]:underline",
        "group-data-[disabled=true]/field:text-disabled-foreground",
        className
      )}
      {...props}
    />
  )
}

/*
 * Render FieldError on every pass and let `children` go empty, so the error can collapse out.
 * It keeps showing the last message while it closes. Before the first error it renders nothing;
 * afterwards a closed error stays mounted with zero height.
 *
 * Rows animate between `0fr` and `1fr`. In a Field the top margin opens and closes with them.
 */
function FieldError({ className, children, ...props }: React.ComponentProps<"div">) {
  const lastContent = React.useRef<React.ReactNode>(null)
  const open = Boolean(children)
  if (open) lastContent.current = children

  if (!lastContent.current) {
    return null
  }

  const message = (
    <div
      className={cn(
        "flex items-start gap-1 font-sans text-caption text-destructive",
        "transition-[translate,var(--theme-color-properties)] duration-base ease-out",
        "starting:-translate-y-1 group-data-closed/field-error:-translate-y-1"
      )}
    >
      <HugeiconsIcon icon={Alert02Icon} strokeWidth={2} className="mt-px size-3.5 shrink-0" />
      <div className="min-w-0">{lastContent.current}</div>
    </div>
  )

  return (
    <div
      data-slot="field-error"
      data-closed={open ? undefined : ""}
      className={cn(
        "group/field-error grid grid-rows-[1fr] opacity-100",
        "transition-[grid-template-rows,margin,opacity,var(--theme-color-properties)] duration-base ease-out",
        "starting:grid-rows-[0fr] starting:opacity-0",
        "data-closed:grid-rows-[0fr] data-closed:opacity-0 data-closed:duration-fast",
        "in-data-[slot=field]:mt-1.5 in-data-[slot=field]:data-closed:mt-0 in-data-[slot=field]:starting:mt-0",
        className
      )}
      {...props}
    >
      {/* The alert remounts on every open so screen readers announce a repeated message. */}
      <div className="min-h-0 overflow-hidden">
        {open ? <div role="alert">{message}</div> : <div aria-hidden>{message}</div>}
      </div>
    </div>
  )
}

export { Field, FieldDescription, FieldError, FieldLabel }
