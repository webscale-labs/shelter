"use client"

import * as React from "react"
import MoreHorizontalIcon from "@hugeicons/core-free-icons/MoreHorizontalIcon"
import { HugeiconsIcon } from "@hugeicons/react"
import { useRender } from "@base-ui/react/use-render"
import { AnimatePresence, motion } from "motion/react"

import { naturalWidth, textStyleOf, useFontsVersion } from "@/lib/text-layout"
import { usePrefersReducedMotion } from "@/lib/motion"
import { cn, duration } from "@/lib/utils"

function Breadcrumb({ ...props }: React.ComponentProps<"nav">) {
  return <nav aria-label="breadcrumb" data-slot="breadcrumb" {...props} />
}

function BreadcrumbList({ className, ...props }: React.ComponentProps<"ol">) {
  return (
    <ol
      data-slot="breadcrumb-list"
      className={cn(
        "flex flex-wrap items-center gap-1.5 text-label break-words text-muted-foreground",
        className
      )}
      {...props}
    />
  )
}

function BreadcrumbItem({ className, ...props }: React.ComponentProps<"li">) {
  return (
    <li
      data-slot="breadcrumb-item"
      className={cn("inline-flex items-center gap-1", className)}
      {...props}
    />
  )
}

/* Text children sit in inline spans, so `link-underline` draws under the words alone. */
function BreadcrumbLink({ className, render, children, ...props }: useRender.ComponentProps<"a">) {
  return useRender({
    defaultTagName: "a",
    render,
    props: {
      "data-slot": "breadcrumb-link",
      className: cn(
        "link-underline rounded-sm outline-2 outline-offset-1 outline-transparent",
        "transition-[var(--theme-color-properties)] duration-base ease-out",
        "hover:text-foreground focus-visible:outline-ring",
        // Forced colours would paint the transparent ring, so it rests at no width there.
        "forced-colors:not-focus-visible:outline-0",
        className
      ),
      children: React.Children.map(children, (child) =>
        typeof child === "string" || typeof child === "number" ? (
          <span data-slot="link-underline-text">{child}</span>
        ) : (
          child
        )
      ),
      ...props,
    },
  })
}

function BreadcrumbPage({ className, ...props }: React.ComponentProps<"span">) {
  return (
    <span
      data-slot="breadcrumb-page"
      role="link"
      aria-disabled="true"
      aria-current="page"
      className={cn("font-bold text-foreground", className)}
      {...props}
    />
  )
}

/* An icon separator such as a chevron mirrors in right-to-left text; the default slash stays a path slash. */
function BreadcrumbSeparator({ children, className, ...props }: React.ComponentProps<"li">) {
  return (
    <li
      data-slot="breadcrumb-separator"
      role="presentation"
      aria-hidden="true"
      className={cn("text-muted-foreground/60 select-none [&>svg]:size-3.5 rtl:[&>svg]:-scale-x-100", className)}
      {...props}
    >
      {children ?? "/"}
    </li>
  )
}

function BreadcrumbEllipsis({ className, ...props }: React.ComponentProps<"span">) {
  return (
    <span
      data-slot="breadcrumb-ellipsis"
      role="presentation"
      aria-hidden="true"
      className={cn("flex size-5 items-center justify-center [&>svg]:size-4", className)}
      {...props}
    >
      <HugeiconsIcon icon={MoreHorizontalIcon} strokeWidth={2} />
      <span className="sr-only">More</span>
    </span>
  )
}

const ease = [0.23, 1, 0.32, 1] as const

const MotionBreadcrumbItem = motion.create(BreadcrumbItem)
const MotionBreadcrumbSeparator = motion.create(BreadcrumbSeparator)

/*
 * Width of an element's content on one line. Text runs measure with pretext in their element's
 * font and round up to 1/64px, the unit browsers lay boxes out in. Icons keep their own box,
 * and padding, borders and flex gaps add up around them.
 */
function intrinsicWidth(element: Element): number {
  if (!(element instanceof HTMLElement)) return element.getBoundingClientRect().width
  const style = getComputedStyle(element)
  const flex = style.display.endsWith("flex")
  let width =
    parseFloat(style.paddingLeft) +
    parseFloat(style.paddingRight) +
    parseFloat(style.borderLeftWidth) +
    parseFloat(style.borderRightWidth)
  let items = 0
  for (const node of element.childNodes) {
    if (node instanceof Element) {
      const position = getComputedStyle(node).position
      if (getComputedStyle(node).display === "none" || position === "absolute" || position === "fixed") continue
      width += intrinsicWidth(node)
      items++
    } else if (node.nodeType === Node.TEXT_NODE && node.textContent) {
      if (flex && !node.textContent.trim()) continue
      width += Math.ceil(naturalWidth(node.textContent, textStyleOf(element)) * 64) / 64
      items++
    }
  }
  if (flex && items > 1) width += (parseFloat(style.columnGap) || 0) * (items - 1)
  return width
}

/**
 * Hides the middle of a long path behind an ellipsis button. Clicking it opens the hidden
 * crumbs inline: the ellipsis shrinks away while the path grows to its full width, and focus
 * moves to the first revealed link.
 *
 * With `fit`, only as many leading crumbs collapse as the list needs to stay on one line. Each
 * crumb's width comes from its text, so the choice is made before paint. As the list resizes,
 * crumbs shrink into the ellipsis or grow back out of it.
 *
 * Children are BreadcrumbItems with BreadcrumbSeparators between them. Keep the separators on
 * either side outside, as siblings in the BreadcrumbList. The crumbs render as a nested list.
 */
function BreadcrumbCollapsible({
  children,
  expanded: expandedProp,
  defaultExpanded = false,
  onExpandedChange,
  fit = false,
  label,
  className,
}: {
  children: React.ReactNode
  expanded?: boolean
  defaultExpanded?: boolean
  onExpandedChange?: (expanded: boolean) => void
  /** Collapse only the crumbs that do not fit the list's width. */
  fit?: boolean
  /** Accessible name for the ellipsis; defaults to "Show N more". */
  label?: string
  className?: string
}) {
  const [uncontrolledExpanded, setUncontrolledExpanded] = React.useState(defaultExpanded)
  const expanded = expandedProp ?? uncontrolledExpanded
  const reduceMotion = usePrefersReducedMotion()
  const listRef = React.useRef<HTMLOListElement>(null)
  const focusOnExpand = React.useRef(false)

  const crumbs = React.Children.toArray(children)
  const items = crumbs.filter((child) => React.isValidElement(child) && child.type === BreadcrumbItem).length

  React.useEffect(() => {
    if (!expanded || !focusOnExpand.current) return
    focusOnExpand.current = false
    listRef.current?.querySelector<HTMLElement>("a[href], button, [tabindex]")?.focus()
  }, [expanded])

  function expand() {
    focusOnExpand.current = true
    if (expandedProp === undefined) setUncontrolledExpanded(true)
    onExpandedChange?.(true)
  }

  // Under reduced motion the width snaps and only opacity fades.
  const collapsed = reduceMotion ? { opacity: 0 } : { width: 0, opacity: 0 }

  // The fit mode grows the ellipsis in to `growTo` pixels; otherwise it appears at once.
  const trigger = (hidden: number, growTo?: number) => (
    <motion.button
      key="ellipsis"
      type="button"
      data-slot="breadcrumb-collapsible-trigger"
      aria-label={label ?? `Show ${hidden} more`}
      aria-expanded={false}
      onClick={expand}
      initial={growTo === undefined ? undefined : collapsed}
      animate={growTo === undefined ? undefined : { width: growTo, opacity: 1 }}
      exit={collapsed}
      transition={{ duration: duration("fast"), ease }}
      className={cn(
        "flex size-5 shrink-0 items-center justify-center overflow-hidden rounded-sm text-muted-foreground",
        "focus-ring outline-transparent focus-visible:outline-ring",
        "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
        "hover:bg-secondary hover:text-foreground [&>svg]:size-4"
      )}
    >
      <HugeiconsIcon icon={MoreHorizontalIcon} strokeWidth={2} />
    </motion.button>
  )

  if (fit) {
    return (
      <BreadcrumbFit
        crumbs={crumbs}
        expanded={expanded}
        reduceMotion={reduceMotion}
        listRef={listRef}
        trigger={trigger}
        className={className}
      />
    )
  }

  return (
    <li data-slot="breadcrumb-collapsible" className={cn("inline-flex items-center", className)}>
      <AnimatePresence initial={false}>
        {expanded ? (
          <motion.ol
            key="crumbs"
            ref={listRef}
            data-slot="breadcrumb-collapsible-list"
            initial={collapsed}
            animate={{ width: "auto", opacity: 1 }}
            transition={{ duration: duration("slower"), ease }}
            // Clipping is only for the grow; afterwards focus rings may spill out.
            onAnimationComplete={() => listRef.current?.style.setProperty("overflow", "visible")}
            className="inline-flex items-center gap-1.5 overflow-hidden whitespace-nowrap"
          >
            {children}
          </motion.ol>
        ) : (
          trigger(items)
        )}
      </AnimatePresence>
    </li>
  )
}

type Fit = { hidden: number; gap: number; ellipsis: number }

/*
 * The fit mode of BreadcrumbCollapsible. Each separator starts a new crumb, so hiding the first
 * `hidden` crumbs leaves the ellipsis, a separator, and the rest of the path. Every crumb stays
 * mounted and inert while hidden, so its text can be measured and it can grow back in place.
 */
function BreadcrumbFit({
  crumbs,
  expanded,
  reduceMotion,
  listRef,
  trigger,
  className,
}: {
  crumbs: ReturnType<typeof React.Children.toArray>
  expanded: boolean
  reduceMotion: boolean
  listRef: React.RefObject<HTMLOListElement | null>
  trigger: (hidden: number, growTo?: number) => React.ReactNode
  className?: string
}) {
  const rootRef = React.useRef<HTMLLIElement>(null)
  const triggerSizeRef = React.useRef<HTMLSpanElement>(null)
  const [fit, setFit] = React.useState<Fit | null>(null)

  let crumb = 0
  const crumbOf = crumbs.map((child, index) => {
    if (index > 0 && React.isValidElement(child) && child.type === BreadcrumbSeparator) crumb++
    return crumb
  })
  const count = crumb + 1

  // A font load re-renders, and the effect below runs after every render.
  useFontsVersion()

  React.useLayoutEffect(() => {
    const root = rootRef.current
    const parent = root?.parentElement
    const list = listRef.current
    if (!root || !parent || !list) return

    function measure() {
      if (!root || !parent || !list) return
      const parentStyle = getComputedStyle(parent)
      const gap = parseFloat(parentStyle.columnGap) || 0
      const siblings = Array.from(parent.children)
      let available =
        parent.getBoundingClientRect().width -
        parseFloat(parentStyle.paddingLeft) -
        parseFloat(parentStyle.paddingRight) -
        parseFloat(parentStyle.borderLeftWidth) -
        parseFloat(parentStyle.borderRightWidth) -
        gap * (siblings.length - 1)
      for (const sibling of siblings) if (sibling !== root) available -= intrinsicWidth(sibling)

      // Widths of each crumb with the gap before it; the first child has none.
      const widths = new Array<number>(count).fill(0)
      Array.from(list.children).forEach((child, index) => {
        widths[crumbOf[index] ?? count - 1] += intrinsicWidth(child) + (index > 0 ? gap : 0)
      })
      const ellipsis = triggerSizeRef.current?.getBoundingClientRect().width ?? 0

      let hidden = 0
      let width = widths.reduce((sum, value) => sum + value, 0)
      while (hidden < count && width > available) {
        width -= widths[hidden]
        if (hidden === 0) width += ellipsis
        hidden++
      }
      setFit((current) =>
        current?.hidden === hidden && current.gap === gap && current.ellipsis === ellipsis
          ? current
          : { hidden, gap, ellipsis }
      )
    }

    measure()
    const observer = new ResizeObserver(measure)
    observer.observe(parent)
    for (const sibling of parent.children) if (sibling !== root) observer.observe(sibling)
    return () => observer.disconnect()
  })

  const hidden = expanded || !fit ? 0 : fit.hidden
  const hiddenItems = crumbs.filter(
    (child, index) => crumbOf[index] < hidden && React.isValidElement(child) && child.type === BreadcrumbItem
  ).length
  const gap = fit?.gap ?? 0
  const transition = {
    duration: duration("slower"),
    ease,
    ...(reduceMotion && { width: { duration: 0 }, marginInlineStart: { duration: 0 } }),
  }

  // The first fit remounts the crumbs, so they start at their fitted widths without animating.
  return (
    <li
      ref={rootRef}
      data-slot="breadcrumb-collapsible"
      data-fit=""
      className={cn("relative inline-flex items-center", className)}
    >
      {/* Holds the ellipsis's size while the ellipsis itself is absent. */}
      <span ref={triggerSizeRef} aria-hidden className="invisible absolute size-5" />
      <AnimatePresence key={fit ? "fit" : "measure"} initial={false}>
        {fit && hidden > 0 && trigger(hiddenItems, fit.ellipsis)}
      </AnimatePresence>
      <ol
        key={fit ? "fit" : "measure"}
        ref={listRef}
        data-slot="breadcrumb-collapsible-list"
        className="inline-flex items-center whitespace-nowrap"
      >
        {crumbs.map((child, index) => {
          if (!React.isValidElement<object>(child)) return child
          const Component =
            child.type === BreadcrumbItem
              ? MotionBreadcrumbItem
              : child.type === BreadcrumbSeparator
                ? MotionBreadcrumbSeparator
                : null
          if (!Component) return child
          const collapsed = crumbOf[index] < hidden
          const margin = index > 0 ? gap : 0
          return (
            <Component
              key={child.key}
              {...child.props}
              inert={collapsed || undefined}
              initial={false}
              animate={
                collapsed
                  ? { width: 0, marginInlineStart: "0px", opacity: 0, overflow: "hidden" }
                  : { width: "auto", marginInlineStart: `${margin}px`, opacity: 1, overflow: "hidden", transitionEnd: { overflow: "visible" } }
              }
              transition={transition}
            />
          )
        })}
      </ol>
    </li>
  )
}

export {
  Breadcrumb,
  BreadcrumbList,
  BreadcrumbItem,
  BreadcrumbLink,
  BreadcrumbPage,
  BreadcrumbSeparator,
  BreadcrumbEllipsis,
  BreadcrumbCollapsible,
}
