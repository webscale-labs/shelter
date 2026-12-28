"use client"

import * as React from "react"
import { Radio as RadioPrimitive } from "@base-ui/react/radio"
import { RadioGroup as RadioGroupPrimitive } from "@base-ui/react/radio-group"

import { Highlight } from "@/components/ui/highlight"
import { RadioDot, RadioDotContext } from "@/components/ui/radio-dot"
import { cn, followPress } from "@/lib/utils"

/* Forced colours paint backgrounds as Canvas, so there the dot keeps a system colour of its own. */
const dotClassName = "pointer-events-none relative z-10 forced-colors:bg-[CanvasText]"

function RadioGroup({
  className,
  value,
  onValueChange,
  children,
  ...props
}: Omit<RadioGroupPrimitive.Props<string>, "className" | "value" | "defaultValue"> & {
  className?: string
  value: string
}) {
  const [enterFromEmpty, setEnterFromEmpty] = React.useState(false)
  const dotId = React.useId()
  const context = React.useMemo(() => ({ value, dotId, enterFromEmpty }), [value, dotId, enterFromEmpty])

  return (
    <RadioDotContext value={context}>
      <RadioGroupPrimitive
        data-slot="radio-group"
        value={value}
        onValueChange={(next, eventDetails) => {
          onValueChange?.(next, eventDetails)
          setEnterFromEmpty(!value)
        }}
        className={cn("relative isolate grid gap-3", className)}
        {...props}
      >
        {/* Hover box for cards; plain items never match, so it stays hidden. */}
        <Highlight itemSelector="[data-slot=radio-group-card]:not([data-disabled])" className="rounded-md" />
        {children}
      </RadioGroupPrimitive>
    </RadioDotContext>
  )
}

function RadioGroupItem({
  className,
  value,
  onPointerDown,
  ...props
}: Omit<RadioPrimitive.Root.Props, "className" | "value"> & { className?: string; value: string }) {
  return (
    <RadioPrimitive.Root
      data-slot="radio-group-item"
      value={value}
      onPointerDown={(event) => {
        onPointerDown?.(event)
        followPress(event)
      }}
      className={cn(
        "peer group/radio relative inline-flex aspect-square size-4 shrink-0 items-center justify-center rounded-full border border-input bg-background",
        "focus-ring outline-transparent focus-visible:outline-ring",
        "transition-[var(--theme-color-properties),outline-width,outline-offset,scale] duration-base ease-out active:not-data-press-off:not-data-disabled:scale-90 not-data-disabled:press-hit-[0.9]",
        "data-checked:border-primary",
        "aria-invalid:outline-destructive",
        "data-disabled:cursor-not-allowed data-disabled:border-disabled data-disabled:bg-disabled",
        className
      )}
      {...props}
    >
      <RadioDot
        value={value}
        slot="radio-group-indicator"
        className={cn(dotClassName, "group-data-disabled/radio:bg-disabled-foreground forced-colors:group-data-disabled/radio:bg-[GrayText]")}
      />
    </RadioPrimitive.Root>
  )
}

/*
 * Hover paints the group's sand box behind the card. Selection shows as the plum border and
 * dot, so a hovered card never looks selected.
 */
function RadioGroupCard({
  className,
  value,
  title,
  description,
  children,
  ...props
}: Omit<RadioPrimitive.Root.Props, "className" | "value" | "title"> & {
  className?: string
  value: string
  title: React.ReactNode
  description?: React.ReactNode
}) {
  return (
    <RadioPrimitive.Root
      data-slot="radio-group-card"
      value={value}
      className={cn(
        "group/radio-card flex w-full gap-3 rounded-md border border-border bg-transparent p-3 text-start font-sans text-card-foreground",
        "focus-ring outline-transparent focus-visible:outline-ring",
        "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
        "data-checked:border-primary",
        // Forced colours draw every border alike, so the checked card adds an inset ring.
        "forced-colors:data-checked:outline-2 forced-colors:data-checked:-outline-offset-2 forced-colors:data-checked:outline-[Highlight]",
        "aria-invalid:outline-destructive",
        "data-disabled:cursor-not-allowed data-disabled:border-border data-disabled:bg-disabled data-disabled:text-disabled-foreground",
        className
      )}
      {...props}
    >
      <span
        aria-hidden
        data-slot="radio-group-card-control"
        className={cn(
          "mt-px flex size-4 shrink-0 items-center justify-center rounded-full border border-input bg-background",
          "transition-[var(--theme-color-properties),scale] duration-base ease-out group-active/radio-card:scale-90",
          "group-data-checked/radio-card:border-primary",
          "group-data-disabled/radio-card:group-active/radio-card:scale-100"
        )}
      >
        <RadioDot
          value={value}
          slot="radio-group-indicator"
          className={cn(dotClassName, "group-data-disabled/radio-card:bg-disabled-foreground forced-colors:group-data-disabled/radio-card:bg-[GrayText]")}
        />
      </span>
      <span data-slot="radio-group-card-content" className="flex min-w-0 flex-1 flex-col gap-0.5">
        <span data-slot="radio-group-card-title" className="text-label font-bold">
          {title}
        </span>
        {description && (
          <span
            data-slot="radio-group-card-description"
            className="text-caption text-muted-foreground group-data-disabled/radio-card:text-disabled-foreground"
          >
            {description}
          </span>
        )}
        {children}
      </span>
    </RadioPrimitive.Root>
  )
}

export { RadioGroup, RadioGroupCard, RadioGroupItem }
