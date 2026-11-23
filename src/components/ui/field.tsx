"use client"

import * as React from "react"
import Alert02Icon from "@hugeicons/core-free-icons/Alert02Icon"
import { HugeiconsIcon } from "@hugeicons/react"
import { cva, type VariantProps } from "class-variance-authority"

import { cn } from "@/lib/utils"
import { AnimatedNumber } from "@/components/ui/animated-number"
import { Label } from "@/components/ui/label"

function FieldSet({ className, ...props }: React.ComponentProps<"fieldset">) {
  return (
    <fieldset
      data-slot="field-set"
      className={cn(
        "flex min-w-0 flex-col gap-4",
        "has-[>[data-slot=checkbox-group]]:gap-3 has-[>[data-slot=radio-group]]:gap-3",
        className
      )}
      {...props}
    />
  )
}

function FieldLegend({
  className,
  variant = "legend",
  ...props
}: React.ComponentProps<"legend"> & { variant?: "legend" | "label" }) {
  return (
    <legend
      data-slot="field-legend"
      data-variant={variant}
      className={cn(
        "text-foreground",
        "data-[variant=legend]:mb-3 data-[variant=legend]:font-display data-[variant=legend]:text-tab",
        "data-[variant=label]:mb-2 data-[variant=label]:font-sans data-[variant=label]:text-label data-[variant=label]:font-bold",
        className
      )}
      {...props}
    />
  )
}

function FieldGroup({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="field-group"
      className={cn(
        "group/field-group flex w-full flex-col gap-4",
        "data-[slot=checkbox-group]:gap-3 *:data-[slot=field-group]:gap-3",
        className
      )}
      {...props}
    />
  )
}

const fieldVariants = cva("group/field w-full", {
  variants: {
    orientation: {
      // Two columns so a FieldHint or FieldCounter sits on the label row; everything else spans both.
      // Rows space with margins rather than a row gap, so a closed FieldError takes no space.
      vertical: [
        "grid grid-cols-[minmax(0,1fr)_auto] items-baseline gap-x-3",
        "[&>*:not(:first-child,[data-slot=field-hint],[data-slot=field-counter],[data-slot=field-error])]:mt-1.5",
        "*:col-span-full *:data-[slot=field-label]:col-span-1 *:data-[slot=field-hint]:col-span-1 *:data-[slot=field-hint]:col-start-2",
        "*:data-[slot=field-counter]:col-span-1 *:data-[slot=field-counter]:col-start-2",
      ],
      horizontal: [
        "flex flex-row items-center gap-2.5",
        "*:data-[slot=field-label]:flex-auto",
        "has-[>[data-slot=field-content]]:items-start",
        "has-[>[data-slot=field-content]]:*:data-[slot=checkbox]:mt-px has-[>[data-slot=field-content]]:*:data-[slot=radio-group-item]:mt-px",
      ],
    },
  },
  defaultVariants: {
    orientation: "vertical",
  },
})

function Field({
  className,
  orientation = "vertical",
  ...props
}: React.ComponentProps<"div"> & VariantProps<typeof fieldVariants>) {
  return (
    <div
      role="group"
      data-slot="field"
      data-orientation={orientation}
      className={cn(fieldVariants({ orientation }), className)}
      {...props}
    />
  )
}

function FieldContent({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="field-content"
      className={cn("flex min-w-0 flex-1 flex-col gap-0.5", className)}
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

function FieldHint({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="field-hint"
      className={cn(
        "justify-self-end text-end font-sans text-caption text-muted-foreground",
        "[&_a]:text-accent [&_a]:underline-offset-4 [&_a]:decoration-accent/40 [&_a:hover]:underline",
        "group-data-[disabled=true]/field:text-disabled-foreground",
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
        "[[data-slot=field-legend]+&]:-mt-2",
        "group-data-[disabled=true]/field:text-disabled-foreground",
        className
      )}
      {...props}
    />
  )
}

/**
 * A count that sits in FieldHint's place on the label row. Changed digits roll. The count turns
 * warning-toned from `warnAt` and destructive above `limit`. Colors fade over `duration-base`.
 *
 * A polite live region speaks only when the count crosses a threshold, so typing stays quiet.
 */
function FieldCounter({
  count,
  warnAt,
  limit,
  showLimit = true,
  warnLabel = limit === undefined ? `Reached ${warnAt}` : `Nearing the limit of ${limit}`,
  overLabel = `Over the limit of ${limit}`,
  className,
  ...props
}: Omit<React.ComponentProps<"div">, "children"> & {
  count: number
  warnAt?: number
  limit?: number
  showLimit?: boolean
  warnLabel?: string
  overLabel?: string
}) {
  const state =
    limit !== undefined && count > limit
      ? "over"
      : warnAt !== undefined && count >= warnAt
        ? "warn"
        : undefined

  return (
    <div
      data-slot="field-counter"
      data-state={state}
      className={cn(
        "justify-self-end text-end font-sans text-caption text-muted-foreground tabular-nums",
        "transition-(--theme-color-properties) duration-base ease-out",
        "data-[state=warn]:text-warning-text data-[state=over]:text-destructive",
        "group-data-[disabled=true]/field:text-disabled-foreground group-data-[disabled=true]/field:data-[state]:text-disabled-foreground",
        className
      )}
      {...props}
    >
      <AnimatedNumber value={count} />
      {showLimit && limit !== undefined && (
        <>
          <span aria-hidden> / {limit.toLocaleString()}</span>
          <span className="sr-only"> of {limit.toLocaleString()}</span>
        </>
      )}
      <span role="status" aria-live="polite" className="sr-only">
        {state === "over" ? overLabel : state === "warn" ? warnLabel : ""}
      </span>
    </div>
  )
}

/*
 * Render FieldError on every pass and let `errors` or `children` go empty, so the error can
 * collapse out. It keeps showing the last message while it closes. Before the first error it
 * renders nothing; afterwards a closed error stays mounted with zero height.
 *
 * Rows animate between `0fr` and `1fr`. In a vertical Field the top margin opens and closes with them.
 */
function FieldError({
  className,
  children,
  errors,
  ...props
}: React.ComponentProps<"div"> & {
  errors?: Array<{ message?: string } | undefined>
}) {
  let content: React.ReactNode = children

  if (!content && errors?.length) {
    const messages = [...new Set(errors.map((error) => error?.message).filter(Boolean))]
    content =
      messages.length === 1 ? (
        messages[0]
      ) : (
        <ul className="flex list-disc flex-col gap-0.5 ps-4">
          {messages.map((message) => (
            <li key={message}>{message}</li>
          ))}
        </ul>
      )
  }

  const lastContent = React.useRef<React.ReactNode>(null)
  const open = Boolean(content)
  if (open) lastContent.current = content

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
        "group-data-[orientation=vertical]/field:mt-1.5",
        "group-data-[orientation=vertical]/field:data-closed:mt-0 group-data-[orientation=vertical]/field:starting:mt-0",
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

export {
  Field,
  FieldContent,
  FieldCounter,
  FieldDescription,
  FieldError,
  FieldGroup,
  FieldHint,
  FieldLabel,
  FieldLegend,
  FieldSet,
  fieldVariants,
}
