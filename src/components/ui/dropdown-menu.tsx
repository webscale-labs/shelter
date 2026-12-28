"use client"

import * as React from "react"
import { Menu as MenuPrimitive } from "@base-ui/react/menu"
import ArrowDown01Icon from "@hugeicons/core-free-icons/ArrowDown01Icon"
import ArrowUp01Icon from "@hugeicons/core-free-icons/ArrowUp01Icon"
import { HugeiconsIcon } from "@hugeicons/react"
import { motion, useReducedMotion } from "motion/react"

import { blinkOnPick, Highlight } from "@/components/ui/highlight"
import { cn, duration, isSecondaryClick, type WithClassName } from "@/lib/utils"

type PositionerProps = Pick<
  React.ComponentProps<typeof MenuPrimitive.Positioner>,
  "side" | "sideOffset" | "align" | "alignOffset" | "collisionPadding"
>

const menuSurface = [
  "relative flex min-w-40 flex-col overflow-hidden rounded-md border bg-popover text-label text-popover-foreground shadow-floating outline-hidden",
  "max-h-(--available-height)",
  "origin-(--transform-origin)",
  /* Grows in from 4px toward the trigger; closing only fades. */
  "transition-[opacity,scale,translate,var(--theme-color-properties)] duration-base ease-out data-ending-style:duration-fast",
  "data-starting-style:scale-[0.97] data-starting-style:opacity-0 data-ending-style:opacity-0",
  "data-starting-style:data-[side=bottom]:-translate-y-1 data-starting-style:data-[side=top]:translate-y-1",
  "data-starting-style:data-[side=left]:translate-x-1 data-starting-style:data-[side=right]:-translate-x-1",
  "data-starting-style:data-[side=inline-start]:translate-x-1 data-starting-style:data-[side=inline-end]:-translate-x-1",
  "rtl:data-starting-style:data-[side=inline-start]:-translate-x-1 rtl:data-starting-style:data-[side=inline-end]:translate-x-1",
]

/*
 * The rows scroll inside the surface, so the edge fade leaves its border and shadow whole.
 * While a scroll arrow moves them, they ignore the pointer, which rests on the arrow.
 */
const menuViewport =
  "relative isolate min-h-0 overflow-x-hidden overflow-y-auto p-1 scrollbar-thin scroll-fade-y data-arrow-scrolling:pointer-events-none"

/* Lies over one end of the rows, covering what scrolled past it. */
const scrollArrow =
  "absolute inset-x-0 z-10 flex h-5 items-center justify-center bg-popover text-muted-foreground"

/* While a scroll arrow is hovered, the rows move about one row per this many milliseconds. */
const SCROLL_ARROW_ROW_MS = 40

/*
 * The pointer type of the latest press on the page, so a menu can tell whether a touch opened it.
 * One capture listener, added the first time a menu renders, serves every menu.
 */
let lastPressPointerType = ""
let pressPointerTypeTracked = false

function trackPressPointerType() {
  if (pressPointerTypeTracked) return
  pressPointerTypeTracked = true
  document.addEventListener(
    "pointerdown",
    (event) => {
      lastPressPointerType = event.pointerType
    },
    { capture: true, passive: true }
  )
}

/*
 * Base UI menus have no scroll arrows, so these stand in. An arrow covers the end of the rows
 * while more of them lie past it, and hovering it scrolls that way until the end, where it goes.
 * They are for the pointer: hidden from assistive tech, and left out of menus a touch opened,
 * where the rows scroll under the finger. They sit outside the scrolling rows, so the edge fade
 * leaves them whole. The rows stop taking the pointer while an arrow scrolls them, so the
 * Highlight's re-hit-test after each scroll can't light the row the pointer crossed last.
 */
function MenuScrollArrows({ viewportRef }: { viewportRef: React.RefObject<HTMLDivElement | null> }) {
  const [touchOpened] = React.useState(() => lastPressPointerType === "touch")
  const [canScroll, setCanScroll] = React.useState({ up: false, down: false })
  const frameRef = React.useRef(0)

  React.useLayoutEffect(() => {
    const viewport = viewportRef.current
    if (touchOpened || !viewport) return

    const update = () => {
      const up = viewport.scrollTop > 1
      const down = viewport.scrollTop + viewport.clientHeight < viewport.scrollHeight - 1
      setCanScroll((previous) => (previous.up === up && previous.down === down ? previous : { up, down }))
    }
    // Rows come and go and change height, which changes how far the list scrolls.
    const resize = new ResizeObserver(update)
    const observeRows = () => {
      resize.disconnect()
      resize.observe(viewport)
      for (const child of viewport.children) resize.observe(child)
    }
    const rows = new MutationObserver(observeRows)
    observeRows()
    rows.observe(viewport, { childList: true })
    viewport.addEventListener("scroll", update, { passive: true })
    update()

    return () => {
      cancelAnimationFrame(frameRef.current)
      resize.disconnect()
      rows.disconnect()
      viewport.removeEventListener("scroll", update)
    }
  }, [viewportRef, touchOpened])

  const stop = () => {
    cancelAnimationFrame(frameRef.current)
    viewportRef.current?.removeAttribute("data-arrow-scrolling")
  }

  const scroll = (direction: 1 | -1) => (event: React.PointerEvent<HTMLDivElement>) => {
    const viewport = viewportRef.current
    if (!viewport || event.pointerType === "touch") return
    cancelAnimationFrame(frameRef.current)
    viewport.setAttribute("data-arrow-scrolling", "")
    const row = viewport.querySelector<HTMLElement>("[role^=menuitem]")
    const speed = (row?.offsetHeight || 28) / SCROLL_ARROW_ROW_MS
    let last: number | null = null
    const step = (now: number) => {
      viewport.scrollTop += direction * speed * (now - (last ?? now))
      last = now
      const end =
        direction > 0
          ? viewport.scrollTop + viewport.clientHeight >= viewport.scrollHeight - 1
          : viewport.scrollTop <= 1
      if (end) stop()
      else frameRef.current = requestAnimationFrame(step)
    }
    frameRef.current = requestAnimationFrame(step)
  }

  if (touchOpened) return null

  return (
    <>
      {canScroll.up && (
        <div
          aria-hidden
          data-slot="dropdown-menu-scroll-up-arrow"
          className={cn(scrollArrow, "top-0")}
          onPointerEnter={scroll(-1)}
          onPointerLeave={stop}
        >
          <HugeiconsIcon icon={ArrowUp01Icon} strokeWidth={2} className="size-3.5" />
        </div>
      )}
      {canScroll.down && (
        <div
          aria-hidden
          data-slot="dropdown-menu-scroll-down-arrow"
          className={cn(scrollArrow, "bottom-0")}
          onPointerEnter={scroll(1)}
          onPointerLeave={stop}
        >
          <HugeiconsIcon icon={ArrowDown01Icon} strokeWidth={2} className="size-3.5" />
        </div>
      )}
    </>
  )
}

/* Rows paint no hover of their own; the menu's Highlight box glides behind them. */
const menuRow = [
  "relative flex min-h-7 cursor-default items-center gap-2 rounded-sm px-2 py-1 text-label outline-hidden select-none",
  "data-disabled:pointer-events-none data-disabled:text-disabled-foreground",
  "[&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4",
]

function DropdownMenu({ ...props }: React.ComponentProps<typeof MenuPrimitive.Root>) {
  return <MenuPrimitive.Root {...props} />
}

/* Base UI opens a menu on mousedown; a secondary click only brings up the context menu. */
function DropdownMenuTrigger({ onMouseDown, ...props }: React.ComponentProps<typeof MenuPrimitive.Trigger>) {
  return (
    <MenuPrimitive.Trigger
      data-slot="dropdown-menu-trigger"
      onMouseDown={(event) => {
        if (isSecondaryClick(event)) event.preventBaseUIHandler()
        onMouseDown?.(event)
      }}
      {...props}
    />
  )
}

function DropdownMenuPopup({
  className,
  side,
  sideOffset,
  align,
  alignOffset,
  collisionPadding,
  children,
  ...props
}: WithClassName<React.ComponentProps<typeof MenuPrimitive.Popup>> & PositionerProps) {
  const viewportRef = React.useRef<HTMLDivElement>(null)
  React.useEffect(trackPressPointerType, [])

  return (
    <MenuPrimitive.Portal>
      {/* A menu whose trigger scrolled out of view hides until it scrolls back. */}
      <MenuPrimitive.Positioner
        className="z-50 outline-hidden data-anchor-hidden:pointer-events-none data-anchor-hidden:opacity-0"
        side={side}
        sideOffset={sideOffset}
        align={align}
        alignOffset={alignOffset}
        collisionPadding={collisionPadding}
      >
        <MenuPrimitive.Popup className={cn(menuSurface, className)} {...props}>
          <div ref={viewportRef} data-slot="dropdown-menu-viewport" className={menuViewport}>
            {children}
            <Highlight itemSelector="[role^=menuitem]" activeSelector="[data-highlighted]" />
          </div>
          <MenuScrollArrows viewportRef={viewportRef} />
        </MenuPrimitive.Popup>
      </MenuPrimitive.Positioner>
    </MenuPrimitive.Portal>
  )
}

function DropdownMenuContent({
  sideOffset = 4,
  ...props
}: WithClassName<React.ComponentProps<typeof MenuPrimitive.Popup>> & PositionerProps) {
  return <DropdownMenuPopup data-slot="dropdown-menu-content" sideOffset={sideOffset} {...props} />
}

function DropdownMenuGroup({ ...props }: React.ComponentProps<typeof MenuPrimitive.Group>) {
  return <MenuPrimitive.Group data-slot="dropdown-menu-group" {...props} />
}

/* Shared by action and link items, so a link row looks like any other row. */
const menuItemClassName = [
  "group/dropdown-menu-item",
  menuRow,
  "[&_svg:not([class*='text-'])]:text-muted-foreground",
  "has-data-[slot=dropdown-menu-item-description]:items-start has-data-[slot=dropdown-menu-item-description]:py-1.5",
  "has-data-[slot=dropdown-menu-item-description]:[&>svg]:mt-px",
]

function DropdownMenuItem({
  className,
  closeOnClick = true,
  onClick,
  ...props
}: WithClassName<React.ComponentProps<typeof MenuPrimitive.Item>>) {
  return (
    <MenuPrimitive.Item
      data-slot="dropdown-menu-item"
      closeOnClick={closeOnClick}
      onClick={closeOnClick ? blinkOnPick(onClick) : onClick}
      className={cn(menuItemClassName, className)}
      {...props}
    />
  )
}

/*
 * A row that is an `<a>`. Client navigation keeps the page, so the menu closes on click by
 * default, as an action item does.
 */
function DropdownMenuLinkItem({
  className,
  closeOnClick = true,
  onClick,
  ...props
}: WithClassName<React.ComponentProps<typeof MenuPrimitive.LinkItem>>) {
  return (
    <MenuPrimitive.LinkItem
      data-slot="dropdown-menu-link-item"
      closeOnClick={closeOnClick}
      onClick={closeOnClick ? blinkOnPick(onClick) : onClick}
      className={cn(menuItemClassName, className)}
      {...props}
    />
  )
}

/* Caption under an item title. Wrap title + description in one element so they stack. */
function DropdownMenuItemDescription({ className, ...props }: React.ComponentProps<"span">) {
  return (
    <span
      data-slot="dropdown-menu-item-description"
      className={cn(
        "block text-caption text-muted-foreground group-data-disabled/dropdown-menu-item:text-disabled-foreground",
        className
      )}
      {...props}
    />
  )
}

const MenuRadioContext = React.createContext<{ value: unknown; dotId: string; enterFromEmpty: boolean }>({
  value: undefined,
  dotId: "dropdown-menu-radio",
  enterFromEmpty: false,
})

const dotSpring = { type: "spring", stiffness: 500, damping: 32, mass: 0.6 } as const

const dotEase = [0.23, 1, 0.32, 1] as const

let radioGroupMounts = 0

function DropdownMenuRadioGroup({
  value,
  onValueChange,
  ...props
}: Omit<React.ComponentProps<typeof MenuPrimitive.RadioGroup>, "defaultValue">) {
  const [enterFromEmpty, setEnterFromEmpty] = React.useState(false)

  // Each mount gets its own layout id, so a reopened menu never glides its dot in from the last popup.
  const [dotId] = React.useState(() => `dropdown-menu-radio-${++radioGroupMounts}`)
  const context = React.useMemo(() => ({ value, dotId, enterFromEmpty }), [value, dotId, enterFromEmpty])

  return (
    <MenuRadioContext value={context}>
      <MenuPrimitive.RadioGroup
        data-slot="dropdown-menu-radio-group"
        value={value}
        onValueChange={(next, eventDetails) => {
          onValueChange?.(next, eventDetails)
          setEnterFromEmpty(value == null)
        }}
        {...props}
      />
    </MenuRadioContext>
  )
}

/*
 * One dot per group, shared through `layoutId`, so a new pick springs over from the old row.
 * A first pick has nothing to travel from, so it scales in instead.
 */
function DropdownMenuRadioDot({ value }: { value: unknown }) {
  const group = React.useContext(MenuRadioContext)
  const reduceMotion = useReducedMotion()

  if (group.value !== value) return null

  return (
    <motion.span
      aria-hidden
      data-slot="dropdown-menu-radio-indicator"
      layoutId={`${group.dotId}-dot`}
      initial={group.enterFromEmpty ? (reduceMotion ? { opacity: 0 } : { opacity: 0, scale: 0.5 }) : false}
      animate={{ opacity: 1, scale: 1 }}
      transition={{ layout: reduceMotion ? { duration: 0 } : dotSpring, default: { duration: duration("base"), ease: dotEase } }}
      className="block size-2 rounded-full bg-primary group-data-disabled/dropdown-menu-radio-item:bg-disabled-foreground"
    />
  )
}

function DropdownMenuRadioItem({
  className,
  children,
  value,
  closeOnClick = false,
  onClick,
  ...props
}: WithClassName<React.ComponentProps<typeof MenuPrimitive.RadioItem>>) {
  return (
    <MenuPrimitive.RadioItem
      data-slot="dropdown-menu-radio-item"
      value={value}
      closeOnClick={closeOnClick}
      onClick={closeOnClick ? blinkOnPick(onClick) : onClick}
      className={cn(menuRow, "group/dropdown-menu-radio-item ps-8", className)}
      {...props}
    >
      <span className="pointer-events-none absolute start-2 flex size-4 items-center justify-center">
        <DropdownMenuRadioDot value={value} />
      </span>
      {children}
    </MenuPrimitive.RadioItem>
  )
}

/* Labels its parent `DropdownMenuGroup` or `DropdownMenuRadioGroup`; render it inside one. */
function DropdownMenuLabel({
  className,
  ...props
}: WithClassName<React.ComponentProps<typeof MenuPrimitive.GroupLabel>>) {
  return (
    <MenuPrimitive.GroupLabel
      data-slot="dropdown-menu-label"
      className={cn("px-2 pt-1.5 pb-1 text-caption tracking-wide text-muted-foreground uppercase", className)}
      {...props}
    />
  )
}

function DropdownMenuSeparator({
  className,
  ...props
}: WithClassName<React.ComponentProps<typeof MenuPrimitive.Separator>>) {
  return (
    <MenuPrimitive.Separator
      data-slot="dropdown-menu-separator"
      className={cn("-mx-1 my-1 h-px bg-border", className)}
      {...props}
    />
  )
}

export {
  DropdownMenu,
  DropdownMenuTrigger,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuLabel,
  DropdownMenuItem,
  DropdownMenuLinkItem,
  DropdownMenuItemDescription,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuSeparator,
}
