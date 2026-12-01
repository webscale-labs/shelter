"use client"

import * as React from "react"
import { Menu as MenuPrimitive } from "@base-ui/react/menu"
import ArrowRight01Icon from "@hugeicons/core-free-icons/ArrowRight01Icon"
import { HugeiconsIcon } from "@hugeicons/react"
import { motion, useReducedMotion } from "motion/react"

import { Highlight } from "@/components/ui/highlight"
import { cn, duration } from "@/lib/utils"

/* Wrappers take plain class strings so they compose with `cn`. */
type WithClassName<T> = Omit<T, "className"> & { className?: string }

type PositionerProps = Pick<
  React.ComponentProps<typeof MenuPrimitive.Positioner>,
  "side" | "sideOffset" | "align" | "alignOffset" | "collisionPadding"
>

const menuSurface = [
  "flex min-w-40 flex-col overflow-hidden rounded-md border bg-popover text-label text-popover-foreground shadow-floating outline-hidden",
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

/* The rows scroll inside the surface, so the edge fade leaves its border and shadow whole. */
const menuViewport =
  "relative isolate min-h-0 overflow-x-hidden overflow-y-auto p-1 scrollbar-thin scroll-fade-y"

/* Rows paint no hover of their own; the menu's Highlight box glides behind them. */
const menuRow = [
  "relative flex min-h-7 cursor-default items-center gap-2 rounded-sm px-2 py-1 text-label outline-hidden select-none",
  "data-disabled:pointer-events-none data-disabled:text-disabled-foreground",
  "[&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4",
]

/*
 * The tick is one stroke normalised to `pathLength="1"`, as in Checkbox. Checking draws it
 * after a short delay; unchecking retracts and fades it. A popup mounts its items already
 * checked, so ticks present on open render without a draw.
 */
const tickClassName = [
  "[stroke-dasharray:1] [stroke-dashoffset:1] opacity-0 transition-[stroke-dashoffset,opacity,var(--theme-color-properties)] duration-fast ease-out",
  "group-data-checked/dropdown-menu-checkbox-item:[stroke-dashoffset:0] group-data-checked/dropdown-menu-checkbox-item:opacity-100",
  "group-data-checked/dropdown-menu-checkbox-item:delay-draw group-data-checked/dropdown-menu-checkbox-item:duration-[var(--duration-draw),calc(var(--duration-draw)/3)]",
]

function DropdownMenu({ ...props }: React.ComponentProps<typeof MenuPrimitive.Root>) {
  return <MenuPrimitive.Root {...props} />
}

function DropdownMenuPortal({ ...props }: React.ComponentProps<typeof MenuPrimitive.Portal>) {
  return <MenuPrimitive.Portal data-slot="dropdown-menu-portal" {...props} />
}

function DropdownMenuTrigger({ ...props }: React.ComponentProps<typeof MenuPrimitive.Trigger>) {
  return <MenuPrimitive.Trigger data-slot="dropdown-menu-trigger" {...props} />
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
  return (
    <MenuPrimitive.Portal>
      <MenuPrimitive.Positioner
        className="z-50 outline-hidden"
        side={side}
        sideOffset={sideOffset}
        align={align}
        alignOffset={alignOffset}
        collisionPadding={collisionPadding}
      >
        <MenuPrimitive.Popup className={cn(menuSurface, className)} {...props}>
          <div data-slot="dropdown-menu-viewport" className={menuViewport}>
            {children}
            <Highlight itemSelector="[role^=menuitem]" activeSelector="[data-highlighted]" />
          </div>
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
  "data-inset:ps-8",
  "data-[variant=default]:[&_svg:not([class*='text-'])]:text-muted-foreground",
  "data-[variant=destructive]:text-destructive",
  "has-data-[slot=dropdown-menu-item-description]:items-start has-data-[slot=dropdown-menu-item-description]:py-1.5",
  "has-data-[slot=dropdown-menu-item-description]:[&>svg]:mt-px",
]

function DropdownMenuItem({
  className,
  inset,
  variant = "default",
  ...props
}: WithClassName<React.ComponentProps<typeof MenuPrimitive.Item>> & {
  inset?: boolean
  variant?: "default" | "destructive"
}) {
  return (
    <MenuPrimitive.Item
      data-slot="dropdown-menu-item"
      data-inset={inset}
      data-variant={variant}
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
  inset,
  closeOnClick = true,
  ...props
}: WithClassName<React.ComponentProps<typeof MenuPrimitive.LinkItem>> & {
  inset?: boolean
}) {
  return (
    <MenuPrimitive.LinkItem
      data-slot="dropdown-menu-link-item"
      data-inset={inset}
      data-variant="default"
      closeOnClick={closeOnClick}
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

/* Checkbox and radio items keep the menu open so several can be toggled; pass `closeOnClick` to close on click. */
function DropdownMenuCheckboxItem({
  className,
  children,
  closeOnClick = false,
  ...props
}: WithClassName<React.ComponentProps<typeof MenuPrimitive.CheckboxItem>>) {
  return (
    <MenuPrimitive.CheckboxItem
      data-slot="dropdown-menu-checkbox-item"
      closeOnClick={closeOnClick}
      className={cn("group/dropdown-menu-checkbox-item", menuRow, "ps-8", className)}
      {...props}
    >
      <span className="pointer-events-none absolute start-2 flex size-4 items-center justify-center">
        {/* Always mounted so the tick can animate out as well as in. */}
        <MenuPrimitive.CheckboxItemIndicator keepMounted className="grid place-items-center">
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
        </MenuPrimitive.CheckboxItemIndicator>
      </span>
      {children}
    </MenuPrimitive.CheckboxItem>
  )
}

const MenuRadioContext = React.createContext<{ value: unknown; dotId: string; enterFromEmpty: boolean }>({
  value: undefined,
  dotId: "dropdown-menu-radio",
  enterFromEmpty: false,
})

/* Same feel as RadioGroup's dot. */
const dotSpring = { type: "spring", stiffness: 500, damping: 32, mass: 0.6 } as const

const dotEase = [0.23, 1, 0.32, 1] as const

let radioGroupMounts = 0

function DropdownMenuRadioGroup({
  value: valueProp,
  defaultValue,
  onValueChange,
  ...props
}: React.ComponentProps<typeof MenuPrimitive.RadioGroup>) {
  const [uncontrolledValue, setUncontrolledValue] = React.useState<unknown>(defaultValue)
  const [enterFromEmpty, setEnterFromEmpty] = React.useState(false)
  const value = valueProp !== undefined ? valueProp : uncontrolledValue

  // Each mount gets its own layout id, so a reopened menu never glides its dot in from the last popup.
  const [dotId] = React.useState(() => `dropdown-menu-radio-${++radioGroupMounts}`)
  const context = React.useMemo(() => ({ value, dotId, enterFromEmpty }), [value, dotId, enterFromEmpty])

  return (
    <MenuRadioContext value={context}>
      <MenuPrimitive.RadioGroup
        data-slot="dropdown-menu-radio-group"
        value={valueProp}
        defaultValue={defaultValue}
        onValueChange={(next, eventDetails) => {
          onValueChange?.(next, eventDetails)
          if (eventDetails.isCanceled) return
          setEnterFromEmpty(value == null)
          if (valueProp === undefined) setUncontrolledValue(next)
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
  ...props
}: WithClassName<React.ComponentProps<typeof MenuPrimitive.RadioItem>>) {
  return (
    <MenuPrimitive.RadioItem
      data-slot="dropdown-menu-radio-item"
      value={value}
      closeOnClick={closeOnClick}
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
  inset,
  ...props
}: WithClassName<React.ComponentProps<typeof MenuPrimitive.GroupLabel>> & {
  inset?: boolean
}) {
  return (
    <MenuPrimitive.GroupLabel
      data-slot="dropdown-menu-label"
      data-inset={inset}
      className={cn(
        "px-2 pt-1.5 pb-1 text-caption tracking-wide text-muted-foreground uppercase data-inset:ps-8",
        className
      )}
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

function DropdownMenuShortcut({ className, ...props }: React.ComponentProps<"span">) {
  return (
    <span
      data-slot="dropdown-menu-shortcut"
      className={cn("ms-auto ps-4 text-caption tracking-wide text-muted-foreground tabular-nums", className)}
      {...props}
    />
  )
}

function DropdownMenuSub({ ...props }: React.ComponentProps<typeof MenuPrimitive.SubmenuRoot>) {
  return <MenuPrimitive.SubmenuRoot {...props} />
}

/* How far the safe triangle starts behind the pointer, and how far it reaches past the submenu. */
const SAFE_AREA_TAIL = 8
const SAFE_AREA_SPREAD = 16
/* A pointer that rests on the triangle this long gives up on the submenu. */
const SAFE_AREA_REST_MS = 400
/* Moving up or down this far without nearing the submenu gives up on it too. */
const SAFE_AREA_STRAY = 6

/*
 * Moving from a submenu trigger toward its submenu often crosses the rows below. While the
 * submenu is open, a triangle reaches from just behind the pointer to the submenu's near edge,
 * a little past its top and bottom. The triangle is part of the trigger, so crossing it keeps
 * the trigger hovered and the rows under it stay quiet. It follows the pointer over the row,
 * freezes once the pointer leaves the row, and folds away when the pointer turns back, drifts
 * up or down, rests, or reaches the submenu.
 *
 * The triangle stays inside the menu's visible rows. Past them there is nothing to cross, and
 * reaching further would make the menu scroll.
 */
function useSubmenuSafeArea() {
  const areaRef = React.useRef<HTMLSpanElement>(null)
  const restTimer = React.useRef(0)
  const pathRef = React.useRef({ x: 0, y: 0, side: 1 })

  React.useEffect(() => () => window.clearTimeout(restTimer.current), [])

  const hide = React.useCallback(() => {
    window.clearTimeout(restTimer.current)
    if (areaRef.current) areaRef.current.hidden = true
  }, [])

  const onPointerMove = React.useCallback(
    (event: React.PointerEvent<HTMLElement>) => {
      const area = areaRef.current
      const trigger = event.currentTarget
      if (!area || event.pointerType !== "mouse") return
      const popupId = trigger.getAttribute("aria-controls")
      const popup = popupId ? trigger.ownerDocument.getElementById(popupId) : null
      if (!popup || !trigger.hasAttribute("data-popup-open")) {
        hide()
        return
      }

      const restartRest = () => {
        window.clearTimeout(restTimer.current)
        restTimer.current = window.setTimeout(hide, SAFE_AREA_REST_MS)
      }
      const { clientX: x, clientY: y } = event
      const from = trigger.getBoundingClientRect()

      if (x < from.left || x >= from.right || y < from.top || y >= from.bottom) {
        const path = pathRef.current
        const progress = (x - path.x) * path.side
        if (progress < 0 || (progress === 0 && Math.abs(y - path.y) > SAFE_AREA_STRAY)) {
          hide()
        } else if (progress > 0) {
          pathRef.current = { x, y, side: path.side }
          restartRest()
        }
        return
      }

      // Menus scale while they open, so lay the triangle out in the trigger's own pixels.
      const scale = trigger.offsetWidth ? from.width / trigger.offsetWidth : 1
      if (!scale) return
      const localX = (clientX: number) => (clientX - from.left) / scale
      const localY = (clientY: number) => (clientY - from.top) / scale
      const to = popup.getBoundingClientRect()
      const side = to.left + to.width / 2 >= from.left + from.width / 2 ? 1 : -1
      const apexX = localX(x - side * SAFE_AREA_TAIL)
      const apexY = localY(y)
      const edgeX = localX(side > 0 ? to.left : to.right)
      const top = localY(to.top - SAFE_AREA_SPREAD)
      const bottom = localY(to.bottom + SAFE_AREA_SPREAD)

      const viewport = trigger.closest<HTMLElement>("[data-slot=dropdown-menu-viewport]")
      const bounds = viewport?.getBoundingClientRect()
      const minX = bounds ? localX(bounds.left) : -Infinity
      const minY = bounds ? localY(bounds.top) : -Infinity
      const maxX = viewport ? minX + viewport.clientWidth : Infinity
      const maxY = viewport ? minY + viewport.clientHeight : Infinity
      const boxLeft = Math.max(Math.min(apexX, edgeX), minX)
      const boxRight = Math.min(Math.max(apexX, edgeX), maxX)
      const boxTop = Math.max(Math.min(top, apexY), minY)
      const boxBottom = Math.min(Math.max(bottom, apexY), maxY)
      if (boxRight <= boxLeft || boxBottom <= boxTop) {
        hide()
        return
      }

      pathRef.current = { x, y, side }
      area.style.left = `${boxLeft}px`
      area.style.top = `${boxTop}px`
      area.style.width = `${boxRight - boxLeft}px`
      area.style.height = `${boxBottom - boxTop}px`
      area.style.clipPath = `polygon(${apexX - boxLeft}px ${apexY - boxTop}px, ${edgeX - boxLeft}px ${top - boxTop}px, ${edgeX - boxLeft}px ${bottom - boxTop}px)`
      area.hidden = false
      restartRest()
    },
    [hide]
  )

  return { areaRef, onPointerMove, onPointerLeave: hide }
}

function DropdownMenuSubTrigger({
  className,
  inset,
  children,
  onPointerMove,
  onPointerLeave,
  ...props
}: WithClassName<React.ComponentProps<typeof MenuPrimitive.SubmenuTrigger>> & {
  inset?: boolean
}) {
  const safeArea = useSubmenuSafeArea()

  return (
    <MenuPrimitive.SubmenuTrigger
      data-slot="dropdown-menu-sub-trigger"
      data-inset={inset}
      className={cn(
        "group/dropdown-menu-sub-trigger",
        menuRow,
        "data-inset:ps-8 data-popup-open:bg-secondary [&_svg:not([class*='text-'])]:text-muted-foreground",
        className
      )}
      onPointerMove={(event) => {
        onPointerMove?.(event)
        safeArea.onPointerMove(event)
      }}
      onPointerLeave={(event) => {
        onPointerLeave?.(event)
        safeArea.onPointerLeave()
      }}
      {...props}
    >
      {children}
      <span
        ref={safeArea.areaRef}
        hidden
        aria-hidden
        data-slot="dropdown-menu-sub-safe-area"
        className="absolute z-10"
      />
      {/* The chevron points and nudges toward the open submenu, which opens on the inline end. */}
      <HugeiconsIcon
        icon={ArrowRight01Icon}
        strokeWidth={2}
        className={cn(
          "ms-auto size-3.5 transition-[translate,var(--theme-color-properties)] duration-fast ease-out rtl:-scale-x-100",
          "group-data-popup-open/dropdown-menu-sub-trigger:translate-x-0.5 group-data-popup-open/dropdown-menu-sub-trigger:duration-base",
          "rtl:group-data-popup-open/dropdown-menu-sub-trigger:-translate-x-0.5"
        )}
      />
    </MenuPrimitive.SubmenuTrigger>
  )
}

function DropdownMenuSubContent(
  props: WithClassName<React.ComponentProps<typeof MenuPrimitive.Popup>> & PositionerProps
) {
  return <DropdownMenuPopup data-slot="dropdown-menu-sub-content" {...props} />
}

export {
  DropdownMenu,
  DropdownMenuPortal,
  DropdownMenuTrigger,
  DropdownMenuPopup,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuLabel,
  DropdownMenuItem,
  DropdownMenuLinkItem,
  DropdownMenuItemDescription,
  DropdownMenuCheckboxItem,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuSeparator,
  DropdownMenuShortcut,
  DropdownMenuSub,
  DropdownMenuSubTrigger,
  DropdownMenuSubContent,
}
