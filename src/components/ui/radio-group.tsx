"use client"

import * as React from "react"
import { Radio as RadioPrimitive } from "@base-ui/react/radio"
import { RadioGroup as RadioGroupPrimitive } from "@base-ui/react/radio-group"
import { motion, useReducedMotion } from "motion/react"

import { Highlight } from "@/components/ui/highlight"
import { cn, duration, followPress } from "@/lib/utils"

const RadioGroupContext = React.createContext<{
  value: string | null
  dotId: string
  enterFromEmpty: boolean
}>({
  value: null,
  dotId: "radio-group",
  enterFromEmpty: false,
})

const dotSpring = { type: "spring", stiffness: 500, damping: 32, mass: 0.6 } as const

const dotEase = [0.23, 1, 0.32, 1] as const

function RadioGroup({
  className,
  value: valueProp,
  defaultValue,
  onValueChange,
  children,
  ...props
}: Omit<RadioGroupPrimitive.Props<string>, "className"> & { className?: string }) {
  const [uncontrolledValue, setUncontrolledValue] = React.useState<string | null>(defaultValue ?? null)
  const [enterFromEmpty, setEnterFromEmpty] = React.useState(false)
  const value = valueProp !== undefined ? valueProp : uncontrolledValue
  const dotId = React.useId()
  const context = React.useMemo(() => ({ value, dotId, enterFromEmpty }), [value, dotId, enterFromEmpty])

  return (
    <RadioGroupContext value={context}>
      <RadioGroupPrimitive
        data-slot="radio-group"
        value={valueProp}
        defaultValue={defaultValue}
        onValueChange={(next, eventDetails) => {
          onValueChange?.(next, eventDetails)
          if (eventDetails.isCanceled) return
          setEnterFromEmpty(!value)
          if (valueProp === undefined) setUncontrolledValue(next)
        }}
        className={cn("relative isolate grid gap-3", className)}
        {...props}
      >
        {/* Hover box for cards; plain items never match, so it stays hidden. */}
        <Highlight itemSelector="[data-slot=radio-group-card]:not([data-disabled])" className="rounded-md" />
        {children}
      </RadioGroupPrimitive>
    </RadioGroupContext>
  )
}

/*
 * One dot per group, shared through `layoutId`, so a new selection springs over from the old one.
 * A first selection has nothing to travel from, so it scales in instead. Forced colours paint
 * backgrounds as Canvas, so there the dot keeps a system colour of its own.
 */
function RadioGroupDot({ value, className }: { value: string; className?: string }) {
  const group = React.useContext(RadioGroupContext)
  const reduceMotion = useReducedMotion()

  if (group.value !== value) return null

  return (
    <motion.span
      aria-hidden
      data-slot="radio-group-indicator"
      layoutId={`${group.dotId}-dot`}
      initial={group.enterFromEmpty ? (reduceMotion ? { opacity: 0 } : { opacity: 0, scale: 0.5 }) : false}
      animate={{ opacity: 1, scale: 1 }}
      transition={{ layout: reduceMotion ? { duration: 0 } : dotSpring, default: { duration: duration("base"), ease: dotEase } }}
      className={cn(
        "pointer-events-none relative z-10 size-2 rounded-full bg-primary",
        "forced-colors:bg-[CanvasText]",
        className
      )}
    />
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
      <RadioGroupDot
        value={value}
        className="group-data-disabled/radio:bg-disabled-foreground forced-colors:group-data-disabled/radio:bg-[GrayText]"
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
        <RadioGroupDot
          value={value}
          className="group-data-disabled/radio-card:bg-disabled-foreground forced-colors:group-data-disabled/radio-card:bg-[GrayText]"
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
