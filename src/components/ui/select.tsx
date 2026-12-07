"use client"

import * as React from "react"
import { Select as SelectPrimitive } from "@base-ui/react/select"
import ArrowDown01Icon from "@hugeicons/core-free-icons/ArrowDown01Icon"
import ArrowUp01Icon from "@hugeicons/core-free-icons/ArrowUp01Icon"
import { HugeiconsIcon } from "@hugeicons/react"

import { blinkOnPick, Highlight } from "@/components/ui/highlight"
import { naturalWidth, textStyleOf, useFontsVersion } from "@/lib/text-layout"
import { cn, isSecondaryClick } from "@/lib/utils"

/* Wrappers take plain class strings so they compose with `cn`. */
type WithClassName<T> = Omit<T, "className"> & { className?: string }

/*
 * The tick is one stroke normalised to `pathLength="1"`, as in Checkbox. Selecting draws it
 * after a short delay; deselecting retracts and fades it. A popup mounts its items already
 * selected, so ticks present on open render without a draw.
 */
const tickClassName = [
  "[stroke-dasharray:1] [stroke-dashoffset:1] opacity-0 transition-[stroke-dashoffset,opacity,var(--theme-color-properties)] duration-fast ease-out",
  "group-data-selected/select-item:[stroke-dashoffset:0] group-data-selected/select-item:opacity-100",
  "group-data-selected/select-item:delay-draw group-data-selected/select-item:duration-[var(--duration-draw),calc(var(--duration-draw)/3)]",
]

/* Text labels the trigger can show, so `fit="widest"` can size it without opening the popup. */
const SelectLabelsContext = React.createContext<{
  labels: string[]
  placeholder: string | null
  setPlaceholder: (placeholder: string | null) => void
} | null>(null)

function textLabels(items: SelectPrimitive.Root.Props<unknown>["items"]): string[] {
  if (!items) return []
  const labels = Array.isArray(items)
    ? items.flatMap((item) => (Array.isArray(item?.items) ? item.items : [item])).map((item) => item?.label)
    : Object.values(items)
  return labels.filter((label) => typeof label === "string" || typeof label === "number").map(String)
}

/* Pass `items` (value → label) when labels differ from values so the trigger shows the label. */
function Select<Value, Multiple extends boolean | undefined = false>(
  props: SelectPrimitive.Root.Props<Value, Multiple>
) {
  const [placeholder, setPlaceholder] = React.useState<string | null>(null)
  const labels = React.useMemo(() => textLabels(props.items), [props.items])
  const context = React.useMemo(() => ({ labels, placeholder, setPlaceholder }), [labels, placeholder])

  return (
    <SelectLabelsContext.Provider value={context}>
      <SelectPrimitive.Root {...props} />
    </SelectLabelsContext.Provider>
  )
}

function SelectGroup({ ...props }: React.ComponentProps<typeof SelectPrimitive.Group>) {
  return <SelectPrimitive.Group data-slot="select-group" {...props} />
}

function valueKey(value: unknown) {
  try {
    return JSON.stringify(value) ?? String(value)
  } catch {
    return String(value)
  }
}

/*
 * Each new value remounts the label, so it rises in as the popup closes. Only the value shown
 * on first render stays still; once the value changes, every later value rises in, including
 * the initial one.
 */
function SelectValue({ ...props }: React.ComponentProps<typeof SelectPrimitive.Value>) {
  const initialKey = React.useRef<string | null>(null)
  const changed = React.useRef(false)
  const setPlaceholder = React.useContext(SelectLabelsContext)?.setPlaceholder
  const placeholder = typeof props.placeholder === "string" ? props.placeholder : null

  React.useLayoutEffect(() => {
    setPlaceholder?.(placeholder)
    return () => setPlaceholder?.(null)
  }, [setPlaceholder, placeholder])

  return (
    <SelectPrimitive.Value
      data-slot="select-value"
      render={(renderProps, state) => {
        const key = valueKey(state.value)
        initialKey.current ??= key
        if (key !== initialKey.current) changed.current = true
        return (
          <span
            {...renderProps}
            key={key}
            data-changed={changed.current || undefined}
            className={cn(
              renderProps.className,
              "data-changed:[animation:dogwoman-rise-in_var(--duration-base)_var(--ease-out)_both]"
            )}
          />
        )
      }}
      {...props}
    />
  )
}

/*
 * WebKit at a fractional device pixel ratio (Safari page zoom, Tern panes) reports `offsetWidth`
 * and `offsetHeight` snapped away from the layout size: 33 for a 31.99px trigger. Floating UI
 * reads that mismatch as a CSS scale (32/33), and Base UI's item-aligned select divides every
 * rect by it, which opened the list about 3% of the trigger's page offset too low (14px at
 * 495px). The trigger and positioner report their rounded layout size instead, which is what
 * the offset sizes are in other engines.
 */
const roundedOffsetSize = new WeakSet<HTMLElement>()

function roundOffsetSize(element: HTMLElement | null) {
  if (!element || roundedOffsetSize.has(element)) return
  roundedOffsetSize.add(element)
  for (const [property, dimension] of [
    ["offsetWidth", "width"],
    ["offsetHeight", "height"],
  ] as const) {
    const native = Object.getOwnPropertyDescriptor(HTMLElement.prototype, property)?.get
    if (!native) continue
    Object.defineProperty(element, property, {
      configurable: true,
      get() {
        /* Border-box size, as every element here is `box-sizing: border-box`. */
        const size = parseFloat(getComputedStyle(element)[dimension])
        return Number.isFinite(size) ? Math.round(size) : native.call(element)
      },
    })
  }
}

/*
 * `fit="widest"` sizes the trigger to its widest text label from the root's `items`, or the
 * placeholder, so picking an option never resizes it. The container's width still caps it;
 * below that the value truncates. Multiple selection joins labels and can still truncate.
 * Pass `fit={{ label }}` to glide to the width of the current label instead.
 * A secondary click (right button, or Control-click on macOS) leaves the popup closed.
 */
function SelectTrigger({
  className,
  size = "default",
  fit,
  style,
  children,
  onMouseDown,
  ...props
}: WithClassName<React.ComponentProps<typeof SelectPrimitive.Trigger>> & {
  size?: "sm" | "default" | "lg"
  fit?: "widest" | { label: string }
}) {
  const labelsContext = React.useContext(SelectLabelsContext)
  const iconRef = React.useRef<SVGSVGElement>(null)
  const fontsVersion = useFontsVersion()
  const [fitWidth, setFitWidth] = React.useState<number | null>(null)

  const widest = fit === "widest" ? labelsContext : null
  const fitLabel = typeof fit === "object" ? fit.label : undefined
  const texts = React.useMemo(() => {
    if (fitLabel !== undefined) return [fitLabel]
    if (!widest) return []
    const { labels, placeholder } = widest
    return placeholder === null ? labels : [...labels, placeholder]
  }, [fitLabel, widest])

  React.useLayoutEffect(() => {
    const icon = iconRef.current
    const trigger = icon?.parentElement
    if (!icon || !trigger || texts.length === 0) {
      setFitWidth(null)
      return
    }

    /* The value inherits its font from the trigger unless it sets its own. */
    const textStyle = textStyleOf(trigger.querySelector("[data-slot=select-value]") ?? trigger)
    const widest = Math.max(...texts.map((text) => naturalWidth(text, textStyle)))
    const box = getComputedStyle(trigger)
    const chrome = [
      box.paddingLeft,
      box.paddingRight,
      box.borderLeftWidth,
      box.borderRightWidth,
      box.columnGap,
      getComputedStyle(icon).width,
    ].reduce((sum, length) => sum + (parseFloat(length) || 0), 0)
    setFitWidth(Math.ceil(widest + chrome))
  }, [texts, size, className, fontsVersion])

  React.useLayoutEffect(() => {
    roundOffsetSize(iconRef.current?.parentElement ?? null)
  })

  return (
    <SelectPrimitive.Trigger
      data-slot="select-trigger"
      data-size={size}
      data-fit={typeof fit === "object" ? "selected" : fit}
      className={cn(
        "group/select-trigger flex w-[var(--select-fit-width,fit-content)] items-center justify-between gap-2 rounded-sm border border-input bg-background font-sans text-label whitespace-nowrap text-foreground select-none",
        "data-[size=default]:h-8 data-[size=default]:pe-2 data-[size=default]:ps-2.5 data-[size=sm]:h-7 data-[size=sm]:pe-1.5 data-[size=sm]:ps-2 data-[size=lg]:h-10 data-[size=lg]:pe-2.5 data-[size=lg]:ps-3",
        "data-fit:max-w-full",
        "data-placeholder:text-muted-foreground",
        // The open ring marks which trigger a popup beside it belongs to. An item-aligned popup
        // (side `none`) lies over the trigger, so the ring would only peek out under its edge.
        "focus-ring outline-transparent focus-visible:outline-ring [:root:not(:has([data-side=none]>[data-slot=select-content]))_&]:data-popup-open:outline-ring",
        "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
        "data-[fit=selected]:transition-[width,var(--theme-color-properties),outline-width,outline-offset]",
        "aria-invalid:outline-destructive aria-invalid:animate-shake",
        "data-disabled:cursor-not-allowed data-disabled:bg-disabled data-disabled:text-disabled-foreground",
        "*:data-[slot=select-value]:line-clamp-1 *:data-[slot=select-value]:flex *:data-[slot=select-value]:items-center *:data-[slot=select-value]:gap-2",
        "[&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4",
        className
      )}
      style={
        fitWidth === null
          ? style
          : (state) => ({ ...(typeof style === "function" ? style(state) : style), "--select-fit-width": `${fitWidth}px` })
      }
      onMouseDown={(event) => {
        if (isSecondaryClick(event)) event.preventBaseUIHandler()
        onMouseDown?.(event)
      }}
      {...props}
    >
      {children}
      <SelectPrimitive.Icon
        render={<HugeiconsIcon ref={iconRef} icon={ArrowDown01Icon} strokeWidth={2} />}
        className={cn(
          "text-muted-foreground transition-[transform,translate,scale,rotate,var(--theme-color-properties)] duration-slow ease-out",
          "group-data-popup-open/select-trigger:rotate-180 group-data-disabled/select-trigger:text-disabled-foreground"
        )}
      />
    </SelectPrimitive.Trigger>
  )
}

/*
 * An arrow over the list's end while more rows lie that way. Hovering it scrolls a row
 * at a time. Base UI hides it for touch, where the list scrolls by swiping.
 */
function SelectScrollArrow({ direction }: { direction: "up" | "down" }) {
  const Arrow = direction === "up" ? SelectPrimitive.ScrollUpArrow : SelectPrimitive.ScrollDownArrow
  return (
    <Arrow
      data-slot={`select-scroll-${direction}-arrow`}
      className={cn(
        "inset-x-0 z-10 flex h-5 cursor-default items-center justify-center bg-popover text-muted-foreground",
        direction === "up" ? "top-0" : "bottom-0",
        "transition-opacity duration-fast ease-out data-starting-style:opacity-0 data-ending-style:opacity-0"
      )}
    >
      <HugeiconsIcon icon={direction === "up" ? ArrowUp01Icon : ArrowDown01Icon} strokeWidth={2} className="size-3.5" />
    </Arrow>
  )
}

/*
 * The default `position="item-aligned"` lays the list over the trigger with the selected
 * item, or the first one, on the value, as a native select does. Base UI falls back to
 * popper placement near a viewport edge, when the list would be too short, and for touch.
 * `position="popper"` always opens the list beside the trigger. Side and align apply to
 * popper placement, including the fallback.
 */
function SelectContent({
  className,
  children,
  position = "item-aligned",
  side,
  sideOffset = 4,
  align = "start",
  alignOffset,
  collisionPadding,
  ...props
}: WithClassName<React.ComponentProps<typeof SelectPrimitive.Popup>> &
  Pick<
    React.ComponentProps<typeof SelectPrimitive.Positioner>,
    "side" | "sideOffset" | "align" | "alignOffset" | "collisionPadding"
  > & {
    position?: "popper" | "item-aligned"
  }) {
  return (
    <SelectPrimitive.Portal>
      {/*
       * The positioner caps popper placement to the available height. Item alignment (side
       * `none`) sets its own height, which a popup `max-h-*` still caps, leaving the positioner
       * taller than the popup. Only the open popup takes the pointer, so a press below a capped
       * popup reaches the page and dismisses it. Hidden while the trigger is scrolled out of
       * view; opacity keeps focus inside the list.
       */}
      <SelectPrimitive.Positioner
        ref={roundOffsetSize}
        className="pointer-events-none z-50 flex flex-col outline-hidden not-data-[side=none]:max-h-(--available-height) data-anchor-hidden:opacity-0"
        alignItemWithTrigger={position === "item-aligned"}
        side={side}
        sideOffset={sideOffset}
        align={align}
        alignOffset={alignOffset}
        collisionPadding={collisionPadding}
      >
        <SelectPrimitive.Popup
          data-slot="select-content"
          className={cn(
            "relative flex w-max min-h-0 flex-col overflow-hidden origin-(--transform-origin)",
            "[--select-max-width:var(--available-width,calc(100dvw_-_2rem))] min-w-[min(max(8rem,var(--anchor-width,0px)),var(--select-max-width))] max-w-(--select-max-width)",
            "[:not([data-anchor-hidden])>&]:data-open:pointer-events-auto",
            "rounded-md border border-border bg-popover font-sans text-label text-popover-foreground shadow-floating outline-hidden",
            /*
             * Grows from the selected row when item-aligned; in popper placement it also slides in
             * from 4px toward the trigger. Closing fades and shrinks back.
             */
            "transition-[opacity,scale,translate,var(--theme-color-properties)] duration-base ease-out data-ending-style:duration-fast",
            "data-starting-style:scale-[0.97] data-starting-style:opacity-0",
            "data-ending-style:scale-[0.97] data-ending-style:opacity-0",
            "data-starting-style:data-[side=bottom]:-translate-y-1 data-starting-style:data-[side=top]:translate-y-1",
            "data-starting-style:data-[side=left]:translate-x-1 data-starting-style:data-[side=right]:-translate-x-1",
            "data-starting-style:data-[side=inline-start]:translate-x-1 data-starting-style:data-[side=inline-end]:-translate-x-1",
            "rtl:data-starting-style:data-[side=inline-start]:-translate-x-1 rtl:data-starting-style:data-[side=inline-end]:translate-x-1",
            className
          )}
          {...props}
        >
          <SelectScrollArrow direction="up" />
          {/* The list scrolls inside the surface, so the edge fade leaves its border and shadow whole. */}
          <SelectPrimitive.List
            data-slot="select-list"
            className="relative isolate min-h-0 overflow-x-hidden overflow-y-auto p-1 scrollbar-thin scroll-fade-y"
          >
            {children}
            <Highlight itemSelector="[role=option]" activeSelector="[data-highlighted]" />
          </SelectPrimitive.List>
          <SelectScrollArrow direction="down" />
        </SelectPrimitive.Popup>
      </SelectPrimitive.Positioner>
    </SelectPrimitive.Portal>
  )
}

/* Labels its parent `SelectGroup`; render it inside one. */
function SelectLabel({
  className,
  ...props
}: WithClassName<React.ComponentProps<typeof SelectPrimitive.GroupLabel>>) {
  return (
    <SelectPrimitive.GroupLabel
      data-slot="select-label"
      className={cn("px-2 py-1 text-caption tracking-wide text-muted-foreground uppercase", className)}
      {...props}
    />
  )
}

/* A pick in a single select blinks its row before the popup closes, as menu picks do. */
function SelectItem({
  className,
  children,
  onClick,
  ...props
}: WithClassName<React.ComponentProps<typeof SelectPrimitive.Item>>) {
  return (
    <SelectPrimitive.Item
      data-slot="select-item"
      onClick={blinkOnPick(onClick, (item) => !item.closest("[aria-multiselectable=true]"))}
      className={cn(
        "group/select-item relative flex h-7 w-full cursor-default items-center gap-2 rounded-sm ps-2 pe-8 text-label outline-none select-none",
        "data-disabled:pointer-events-none data-disabled:text-disabled-foreground",
        "[&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4",
        className
      )}
      {...props}
    >
      <span data-slot="select-item-indicator" className="absolute end-2 flex size-4 items-center justify-center">
        {/* Always mounted so the tick can animate out as well as in. */}
        <SelectPrimitive.ItemIndicator keepMounted className="grid place-items-center">
          <svg
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            strokeWidth={2}
            strokeLinecap="round"
            strokeLinejoin="round"
            className="size-4"
          >
            {/* Tick02 geometry from HugeIcons. */}
            <path d="M5 14L8.5 17.5L19 6.5" pathLength={1} className={cn(tickClassName)} />
          </svg>
        </SelectPrimitive.ItemIndicator>
      </span>
      <SelectPrimitive.ItemText data-slot="select-item-text" className="flex min-w-0 items-center gap-2 whitespace-nowrap">
        {typeof children === "string" ? <span className="truncate">{children}</span> : children}
      </SelectPrimitive.ItemText>
    </SelectPrimitive.Item>
  )
}

function SelectSeparator({
  className,
  ...props
}: WithClassName<React.ComponentProps<typeof SelectPrimitive.Separator>>) {
  return (
    <SelectPrimitive.Separator
      data-slot="select-separator"
      className={cn("pointer-events-none -mx-1 my-1 h-px bg-border", className)}
      {...props}
    />
  )
}

export {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectLabel,
  SelectSeparator,
  SelectTrigger,
  SelectValue,
}
