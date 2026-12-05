"use client"

import * as React from "react"
import { Combobox as ComboboxPrimitive } from "@base-ui/react/combobox"
import ArrowDown01Icon from "@hugeicons/core-free-icons/ArrowDown01Icon"
import Cancel01Icon from "@hugeicons/core-free-icons/Cancel01Icon"
import { HugeiconsIcon } from "@hugeicons/react"

import { Highlight } from "@/components/ui/highlight"
import { MiddleTruncate } from "@/components/ui/middle-truncate"
import { cn, isSecondaryClick } from "@/lib/utils"

type WithClassName<T> = Omit<T, "className"> & { className?: string }

const ChipsMotionContext = React.createContext<React.RefObject<boolean> | null>(null)

function Combobox<Value, Multiple extends boolean | undefined = false, Item = Value>(
  props: ComboboxPrimitive.Root.Props<Value, Multiple, Item>
) {
  return <ComboboxPrimitive.Root {...props} />
}

/* Base UI labels trigger-only compositions here; label a searchable input with FieldLabel. */
function ComboboxLabel({
  className,
  ...props
}: WithClassName<React.ComponentProps<typeof ComboboxPrimitive.Label>>) {
  return (
    <ComboboxPrimitive.Label
      data-slot="combobox-label"
      className={cn("font-sans text-label font-bold text-foreground data-disabled:text-disabled-foreground", className)}
      {...props}
    />
  )
}

/* Group the input, clear button and trigger so the popup anchors to the whole control. */
function ComboboxInputGroup({
  className,
  ...props
}: WithClassName<React.ComponentProps<typeof ComboboxPrimitive.InputGroup>>) {
  return (
    <ComboboxPrimitive.InputGroup
      data-slot="combobox-input-group"
      className={cn(
        "group/combobox-control flex min-h-8 w-full min-w-0 items-center gap-1 rounded-sm border border-input bg-background pe-1 font-sans text-label text-foreground",
        "focus-ring outline-transparent has-[:focus-visible]:outline-ring data-popup-open:outline-ring",
        "transition-[outline-width,outline-offset,var(--theme-color-properties)] duration-base ease-out",
        "data-invalid:outline-destructive aria-invalid:outline-destructive has-[[aria-invalid=true]]:outline-destructive has-[[aria-invalid=true]]:animate-shake",
        "data-disabled:cursor-not-allowed data-disabled:bg-disabled data-disabled:text-disabled-foreground",
        "[&>[data-slot=combobox-input]]:h-7.5 [&_[data-slot=combobox-input]]:border-0 [&_[data-slot=combobox-input]]:bg-transparent [&_[data-slot=combobox-input]]:outline-none [&_[data-slot=combobox-input]]:animate-none",
        className
      )}
      {...props}
    />
  )
}

/* A secondary click (right button, or Control-click on macOS) on the input or trigger leaves the popup closed. */
function ComboboxInput({
  className,
  onMouseDown,
  ...props
}: WithClassName<React.ComponentProps<typeof ComboboxPrimitive.Input>>) {
  return (
    <ComboboxPrimitive.Input
      data-slot="combobox-input"
      className={cn(
        "h-8 w-full min-w-0 rounded-sm border border-input bg-background px-2.5 font-sans text-label text-foreground",
        "placeholder:text-muted-foreground focus-ring outline-transparent focus-visible:outline-ring",
        "transition-[outline-width,outline-offset,var(--theme-color-properties)] duration-base ease-out",
        "aria-invalid:outline-destructive aria-invalid:animate-shake data-invalid:outline-destructive",
        "disabled:cursor-not-allowed disabled:bg-disabled disabled:text-disabled-foreground disabled:placeholder:text-disabled-foreground",
        "[&::-webkit-search-cancel-button]:appearance-none [&::-webkit-search-decoration]:appearance-none",
        className
      )}
      onMouseDown={(event) => {
        if (isSecondaryClick(event)) event.preventBaseUIHandler()
        onMouseDown?.(event)
      }}
      {...props}
    />
  )
}

const controlButton = [
  "inline-flex size-6 shrink-0 items-center justify-center rounded-sm text-muted-foreground",
  "hover:bg-secondary hover:text-foreground focus-ring outline-transparent focus-visible:outline-ring",
  "transition-[opacity,var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
  "data-disabled:pointer-events-none data-disabled:text-disabled-foreground",
  "[&_svg]:pointer-events-none [&_svg]:size-4 [&_svg]:shrink-0",
]

function ComboboxTrigger({
  className,
  children,
  onMouseDown,
  ...props
}: WithClassName<React.ComponentProps<typeof ComboboxPrimitive.Trigger>>) {
  return (
    <ComboboxPrimitive.Trigger
      data-slot="combobox-trigger"
      aria-label="Show options"
      className={cn("group/combobox-trigger", controlButton, className)}
      onMouseDown={(event) => {
        if (isSecondaryClick(event)) event.preventBaseUIHandler()
        onMouseDown?.(event)
      }}
      {...props}
    >
      {children ?? (
        <ComboboxPrimitive.Icon
          render={<HugeiconsIcon icon={ArrowDown01Icon} strokeWidth={2} />}
          className="transition-[transform,translate,scale,rotate,var(--theme-color-properties)] duration-slow ease-out group-data-popup-open/combobox-trigger:rotate-180"
        />
      )}
    </ComboboxPrimitive.Trigger>
  )
}

function ComboboxClear({
  className,
  children,
  ...props
}: WithClassName<React.ComponentProps<typeof ComboboxPrimitive.Clear>>) {
  return (
    <ComboboxPrimitive.Clear
      data-slot="combobox-clear"
      aria-label="Clear selection"
      className={cn(
        controlButton,
        "data-starting-style:opacity-0 data-ending-style:pointer-events-none data-ending-style:opacity-0 data-ending-style:duration-fast",
        "not-data-visible:pointer-events-none not-data-visible:opacity-0 not-data-visible:not-data-ending-style:invisible",
        className
      )}
      {...props}
    >
      {children ?? <HugeiconsIcon icon={Cancel01Icon} strokeWidth={2} />}
    </ComboboxPrimitive.Clear>
  )
}

function ComboboxContent({
  className,
  side = "bottom",
  sideOffset = 4,
  align = "start",
  alignOffset,
  collisionPadding,
  anchor,
  ...props
}: WithClassName<React.ComponentProps<typeof ComboboxPrimitive.Popup>> &
  Pick<
    React.ComponentProps<typeof ComboboxPrimitive.Positioner>,
    "side" | "sideOffset" | "align" | "alignOffset" | "collisionPadding" | "anchor"
  >) {
  return (
    <ComboboxPrimitive.Portal>
      {/* Hidden while the input scrolls out of view; opacity keeps focus where it is. */}
      <ComboboxPrimitive.Positioner
        className="z-50 outline-hidden data-anchor-hidden:pointer-events-none data-anchor-hidden:opacity-0"
        side={side}
        sideOffset={sideOffset}
        align={align}
        alignOffset={alignOffset}
        collisionPadding={collisionPadding}
        anchor={anchor}
      >
        <ComboboxPrimitive.Popup
          data-slot="combobox-content"
          className={cn(
            "flex max-h-(--available-height) min-w-[max(8rem,var(--anchor-width))] flex-col overflow-hidden origin-(--transform-origin)",
            "rounded-md border border-border bg-popover font-sans text-label text-popover-foreground shadow-floating outline-hidden",
            "transition-[opacity,scale,translate,var(--theme-color-properties)] duration-base ease-out data-ending-style:duration-fast",
            "data-starting-style:scale-[0.97] data-starting-style:opacity-0 data-ending-style:scale-[0.97] data-ending-style:opacity-0",
            "data-starting-style:data-[side=bottom]:-translate-y-1 data-starting-style:data-[side=top]:translate-y-1",
            "data-starting-style:data-[side=left]:translate-x-1 data-starting-style:data-[side=right]:-translate-x-1",
            "data-starting-style:data-[side=inline-start]:translate-x-1 data-starting-style:data-[side=inline-end]:-translate-x-1",
            "rtl:data-starting-style:data-[side=inline-start]:-translate-x-1 rtl:data-starting-style:data-[side=inline-end]:translate-x-1",
            className
          )}
          {...props}
        />
      </ComboboxPrimitive.Positioner>
    </ComboboxPrimitive.Portal>
  )
}

/* Keep the collection inside the list so filtering and keyboard indices stay in sync. */
function ComboboxList({
  className,
  children,
  ...props
}: WithClassName<React.ComponentProps<typeof ComboboxPrimitive.List>>) {
  return (
    <ComboboxPrimitive.List
      data-slot="combobox-list"
      className={cn(
        "relative isolate min-h-0 overflow-x-hidden overflow-y-auto p-1 scrollbar-thin scroll-fade-y data-empty:p-0",
        className
      )}
      {...props}
    >
      {typeof children === "function" ? (
        <ComboboxPrimitive.Collection>{children}</ComboboxPrimitive.Collection>
      ) : children}
      <Highlight itemSelector="[role=option]" activeSelector="[data-highlighted]" />
    </ComboboxPrimitive.List>
  )
}

function ComboboxItem({
  className,
  children,
  ...props
}: WithClassName<React.ComponentProps<typeof ComboboxPrimitive.Item>>) {
  return (
    <ComboboxPrimitive.Item
      data-slot="combobox-item"
      className={cn(
        "group/combobox-item relative flex min-h-7 w-full cursor-default items-center gap-2 rounded-sm py-1 ps-2 pe-8 text-label outline-none select-none",
        "data-disabled:pointer-events-none data-disabled:text-disabled-foreground",
        "[&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4",
        className
      )}
      {...props}
    >
      {children}
      <ComboboxPrimitive.ItemIndicator
        keepMounted
        data-slot="combobox-item-indicator"
        className="pointer-events-none absolute end-2 grid size-4 place-items-center"
      >
        <svg
          aria-hidden
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth={2}
          strokeLinecap="round"
          strokeLinejoin="round"
          className="size-4"
        >
          <path
            d="M5 14L8.5 17.5L19 6.5"
            pathLength={1}
            className={cn(
              "[stroke-dasharray:1] [stroke-dashoffset:1] opacity-0 transition-[stroke-dashoffset,opacity,var(--theme-color-properties)] duration-fast ease-out",
              "group-data-selected/combobox-item:[stroke-dashoffset:0] group-data-selected/combobox-item:opacity-100",
              "group-data-selected/combobox-item:delay-draw group-data-selected/combobox-item:duration-[var(--duration-draw),calc(var(--duration-draw)/3)]"
            )}
          />
        </svg>
      </ComboboxPrimitive.ItemIndicator>
    </ComboboxPrimitive.Item>
  )
}

function ComboboxEmpty({
  className,
  ...props
}: WithClassName<React.ComponentProps<typeof ComboboxPrimitive.Empty>>) {
  return (
    <ComboboxPrimitive.Empty
      data-slot="combobox-empty"
      className={cn("px-3 py-4 text-center text-label text-muted-foreground empty:p-0", className)}
      {...props}
    />
  )
}

function ComboboxValue(props: React.ComponentProps<typeof ComboboxPrimitive.Value>) {
  const previousValue = React.useRef<unknown>(undefined)
  const initialized = React.useRef(false)
  const revision = React.useRef(0)

  if (typeof props.children === "function") {
    return <ComboboxPrimitive.Value {...props} />
  }

  return (
    <ComboboxPrimitive.Value>
      {(value: unknown) => {
        if (initialized.current && !Object.is(previousValue.current, value)) {
          revision.current += 1
        }
        previousValue.current = value
        initialized.current = true

        return (
          <span
            key={revision.current}
            data-slot="combobox-value"
            data-changed={revision.current > 0 || undefined}
            className="motion-safe:data-changed:[animation:dogwoman-rise-in_var(--duration-base)_var(--ease-out)_both]"
          >
            <ComboboxPrimitive.Value {...props} />
          </span>
        )
      }}
    </ComboboxPrimitive.Value>
  )
}

/* Render chips in selected-value order; Base UI uses their indices for removal and arrow keys. */
function ComboboxChips({
  className,
  ...props
}: WithClassName<React.ComponentProps<typeof ComboboxPrimitive.Chips>>) {
  const mounted = React.useRef(false)

  React.useEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
    }
  }, [])

  return (
    <ChipsMotionContext.Provider value={mounted}>
      <ComboboxPrimitive.Chips
        data-slot="combobox-chips"
        className={cn(
          "flex min-h-7.5 min-w-0 flex-1 flex-wrap items-center gap-1 py-0.5 ps-1",
          "[&_[data-slot=combobox-input]]:h-6 [&_[data-slot=combobox-input]]:w-24 [&_[data-slot=combobox-input]]:flex-1 [&_[data-slot=combobox-input]]:px-1.5",
          className
        )}
        {...props}
      />
    </ChipsMotionContext.Provider>
  )
}

function ComboboxChip({
  className,
  ...props
}: WithClassName<React.ComponentProps<typeof ComboboxPrimitive.Chip>>) {
  const mounted = React.useContext(ChipsMotionContext)
  const added = React.useRef(mounted?.current ?? false)

  return (
    <ComboboxPrimitive.Chip
      data-slot="combobox-chip"
      data-added={added.current || undefined}
      className={cn(
        "inline-flex h-6 max-w-full items-center gap-1 rounded-sm border border-border bg-secondary ps-1.5 pe-0.5 font-sans text-caption text-secondary-foreground",
        "focus-ring outline-transparent focus-visible:outline-ring focus-visible:bg-secondary-hover",
        "transition-[outline-width,outline-offset,var(--theme-color-properties)] duration-base ease-out",
        "motion-safe:data-added:[animation:dogwoman-rise-in_var(--duration-base)_var(--ease-out)_both]",
        "data-disabled:bg-disabled data-disabled:text-disabled-foreground [&>span]:truncate",
        className
      )}
      {...props}
    />
  )
}

/* A chip's text, shortened from the middle so both ends of a long value such as an email show. */
function ComboboxChipLabel(props: React.ComponentProps<typeof MiddleTruncate>) {
  return <MiddleTruncate data-slot="combobox-chip-label" {...props} />
}

function ComboboxChipRemove({
  className,
  children,
  ...props
}: WithClassName<React.ComponentProps<typeof ComboboxPrimitive.ChipRemove>>) {
  return (
    <ComboboxPrimitive.ChipRemove
      data-slot="combobox-chip-remove"
      aria-label="Remove selection"
      className={cn(
        controlButton,
        "size-4 hover:bg-background [&_svg]:size-3",
        className
      )}
      {...props}
    >
      {children ?? <HugeiconsIcon icon={Cancel01Icon} strokeWidth={2} />}
    </ComboboxPrimitive.ChipRemove>
  )
}

function ComboboxGroup(props: React.ComponentProps<typeof ComboboxPrimitive.Group>) {
  return <ComboboxPrimitive.Group data-slot="combobox-group" {...props} />
}

function ComboboxGroupLabel({
  className,
  ...props
}: WithClassName<React.ComponentProps<typeof ComboboxPrimitive.GroupLabel>>) {
  return (
    <ComboboxPrimitive.GroupLabel
      data-slot="combobox-group-label"
      className={cn("px-2 py-1 text-caption tracking-wide text-muted-foreground uppercase", className)}
      {...props}
    />
  )
}

function ComboboxSeparator({
  className,
  ...props
}: WithClassName<React.ComponentProps<typeof ComboboxPrimitive.Separator>>) {
  return (
    <ComboboxPrimitive.Separator
      data-slot="combobox-separator"
      className={cn("pointer-events-none mx-1 my-1 h-px bg-border", className)}
      {...props}
    />
  )
}

const ComboboxCollection = ComboboxPrimitive.Collection
const ComboboxStatus = ComboboxPrimitive.Status
const createComboboxItems = ComboboxPrimitive.createItems
const useComboboxFilter = ComboboxPrimitive.useFilter

export {
  Combobox,
  ComboboxChip,
  ComboboxChipLabel,
  ComboboxChipRemove,
  ComboboxChips,
  ComboboxClear,
  ComboboxCollection,
  ComboboxContent,
  ComboboxEmpty,
  ComboboxGroup,
  ComboboxGroupLabel,
  ComboboxInput,
  ComboboxInputGroup,
  ComboboxItem,
  ComboboxLabel,
  ComboboxList,
  ComboboxSeparator,
  ComboboxStatus,
  ComboboxTrigger,
  ComboboxValue,
  createComboboxItems,
  useComboboxFilter,
}
