"use client"

import * as React from "react"
import { Toggle as TogglePrimitive } from "@base-ui/react/toggle"
import { ToggleGroup as ToggleGroupPrimitive } from "@base-ui/react/toggle-group"
import { cva } from "class-variance-authority"
import { motion, useReducedMotion } from "motion/react"

import { cn, duration } from "@/lib/utils"

type ToggleGroupSize = "default" | "sm"

type ToggleGroupSharedProps = Omit<
  ToggleGroupPrimitive.Props,
  "className" | "value" | "defaultValue" | "onValueChange" | "multiple"
> & {
  className?: string
  size?: ToggleGroupSize | null
}

type ToggleGroupSingleProps = ToggleGroupSharedProps & {
  type: "single"
  value?: string
  defaultValue?: string
  onValueChange?: (value: string, eventDetails: ToggleGroupPrimitive.ChangeEventDetails) => void
}

type ToggleGroupMultipleProps = ToggleGroupSharedProps & {
  type: "multiple"
  value?: string[]
  defaultValue?: string[]
  onValueChange?: (value: string[], eventDetails: ToggleGroupPrimitive.ChangeEventDetails) => void
}

type ToggleGroupProps = ToggleGroupSingleProps | ToggleGroupMultipleProps

const ToggleGroupContext = React.createContext<{
  type: "single" | "multiple"
  value: string
  size: ToggleGroupSize
  pillId: string
}>({ type: "single", value: "", size: "default", pillId: "toggle-group" })

const pillEase = [0.23, 1, 0.32, 1] as const

const toggleGroupItemVariants = cva(
  [
    "relative inline-flex shrink-0 items-center justify-center gap-1.5 whitespace-nowrap rounded-sm font-sans select-none",
    "text-muted-foreground hover:text-foreground data-pressed:text-foreground",
    "focus-ring outline-transparent focus-visible:outline-ring",
    "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
    "data-disabled:pointer-events-none data-disabled:text-disabled-foreground",
    "[&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4",
  ],
  {
    variants: {
      type: {
        single: "",
        // Forced colours draw every border alike, so a pressed item adds an inset ring there.
        multiple: [
          "border border-transparent",
          "data-pressed:border-border data-pressed:bg-background",
          "forced-colors:data-pressed:outline-2 forced-colors:data-pressed:-outline-offset-2 forced-colors:data-pressed:outline-[Highlight]",
        ],
      },
      size: {
        default: "h-7 px-3 text-label",
        sm: "h-6 px-2.5 text-caption [&_svg:not([class*='size-'])]:size-3.5",
      },
    },
    defaultVariants: {
      type: "single",
      size: "default",
    },
  }
)

function ToggleGroup(props: ToggleGroupProps) {
  const pillId = React.useId()
  const resolvedSize = props.size ?? "default"
  const [uncontrolledValue, setUncontrolledValue] = React.useState(
    props.type === "single" ? (props.defaultValue ?? "") : ""
  )
  const value = props.type === "single" ? (props.value ?? uncontrolledValue) : ""
  const context = React.useMemo(
    () => ({ type: props.type, value, size: resolvedSize, pillId }),
    [props.type, value, resolvedSize, pillId]
  )

  const shared = {
    "data-slot": "toggle-group",
    "data-size": resolvedSize,
    className: cn(
      "isolate inline-flex w-fit items-center gap-0.5 rounded-md bg-secondary p-0.5",
      props.className
    ),
  }

  // Single select owns its value as a string so the sliding pill knows where to land.
  let root: React.ReactNode
  if (props.type === "single") {
    const {
      type: _type,
      size: _size,
      className: _className,
      defaultValue: _defaultValue,
      value: valueProp,
      onValueChange,
      ...rest
    } = props
    root = (
      <ToggleGroupPrimitive
        {...rest}
        {...shared}
        value={value ? [value] : []}
        onValueChange={(groupValue, eventDetails) => {
          const next = groupValue[0] ?? ""
          if (valueProp === undefined) setUncontrolledValue(next)
          onValueChange?.(next, eventDetails)
        }}
      />
    )
  } else {
    const { type: _type, size: _size, className: _className, ...rest } = props
    root = <ToggleGroupPrimitive {...rest} {...shared} multiple />
  }

  return <ToggleGroupContext value={context}>{root}</ToggleGroupContext>
}

function ToggleGroupItem({
  className,
  value,
  children,
  ...props
}: Omit<TogglePrimitive.Props, "className" | "value"> & { className?: string; value: string }) {
  const group = React.useContext(ToggleGroupContext)
  const reduceMotion = useReducedMotion()

  return (
    <TogglePrimitive
      data-slot="toggle-group-item"
      data-size={group.size}
      value={value}
      className={cn(toggleGroupItemVariants({ type: group.type, size: group.size }), className)}
      {...props}
    >
      {children}
      {group.type === "single" && group.value === value && (
        <motion.span
          aria-hidden
          data-slot="toggle-group-pill"
          layoutId={`${group.pillId}-pill`}
          transition={reduceMotion ? { duration: 0 } : { type: "tween", ease: pillEase, duration: duration("slower") }}
          style={{ borderRadius: 4 }}
          className="pointer-events-none absolute inset-0 -z-10 rounded-sm border bg-background"
        />
      )}
    </TogglePrimitive>
  )
}

export { ToggleGroup, ToggleGroupItem }
