"use client"

import * as React from "react"
import { useRender } from "@base-ui/react/use-render"
import ArrowLeft01Icon from "@hugeicons/core-free-icons/ArrowLeft01Icon"
import ArrowRight01Icon from "@hugeicons/core-free-icons/ArrowRight01Icon"
import { HugeiconsIcon } from "@hugeicons/react"

import { Button } from "@/components/ui/button"
import { naturalWidth, useTextStyle } from "@/lib/text-layout"
import { cn } from "@/lib/utils"

/* Width of the previous and next columns, which share the space beside the indicator. */
const PagerColumnContext = React.createContext<number | null>(null)

/*
 * Previous, indicator and next keep fixed columns, so leaving out a boundary link never moves
 * the indicator. With `keyboard`, ← and → follow the previous and next links while focus is on
 * the page body or inside the pager. Controls elsewhere keep their arrow keys.
 */
function Pager({
  className,
  keyboard = false,
  ref,
  children,
  ...props
}: React.ComponentProps<"nav"> & { keyboard?: boolean }) {
  const navRef = React.useRef<HTMLElement>(null)
  const [columnWidth, setColumnWidth] = React.useState<number | null>(null)

  // The resolved grid tracks give the column width; the indicator's size changes it too.
  React.useLayoutEffect(() => {
    const nav = navRef.current
    if (!nav) return
    const measure = () => setColumnWidth(parseFloat(getComputedStyle(nav).gridTemplateColumns) || 0)
    measure()
    const observer = new ResizeObserver(measure)
    observer.observe(nav)
    const indicator = nav.querySelector("[data-slot=pager-indicator]")
    if (indicator) observer.observe(indicator)
    return () => observer.disconnect()
  }, [children])

  React.useEffect(() => {
    if (!keyboard) return
    function onKeyDown(event: KeyboardEvent) {
      if (event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return
      const nav = navRef.current
      if (!nav || (event.key !== "ArrowLeft" && event.key !== "ArrowRight")) return

      // Previous sits on the reading start, so in right-to-left text → goes back.
      const towardStart = (event.key === "ArrowLeft") !== (getComputedStyle(nav).direction === "rtl")
      const slot = towardStart ? "pager-previous" : "pager-next"
      const target = event.target
      if (target !== document.body && !(target instanceof Node && nav.contains(target))) return
      const link = nav.querySelector<HTMLElement>(`[data-slot=${slot}]`)
      if (!link || link.matches(":disabled, [aria-disabled=true]")) return
      event.preventDefault()
      link.click()
    }
    document.addEventListener("keydown", onKeyDown)
    return () => document.removeEventListener("keydown", onKeyDown)
  }, [keyboard])

  const setRef = React.useCallback(
    (node: HTMLElement | null) => {
      navRef.current = node
      if (typeof ref === "function") return ref(node)
      if (ref) ref.current = node
    },
    [ref]
  )

  return (
    <nav
      ref={setRef}
      aria-label="Pages"
      data-slot="pager"
      className={cn("grid grid-cols-[minmax(0,1fr)_auto_minmax(0,1fr)] items-center gap-4", className)}
      {...props}
    >
      <PagerColumnContext value={columnWidth}>{children}</PagerColumnContext>
    </nav>
  )
}

type PagerLinkProps = React.ComponentProps<typeof Button> & { href?: string }

/* The arrow nudges 2px toward where the link leads on hover or keyboard focus. */
const arrowNudge =
  "transition-[translate,var(--theme-color-properties)] duration-fast ease-out group-hover/button:duration-base group-focus-visible/button:duration-base"

/*
 * Whether the label overflows its column. The label's natural width plus the button's padding,
 * gap and arrow decides it before paint, so a label never truncates. Padding is read while the
 * label shows, since the icon-only form has none.
 */
function useIconOnly(labelRef: React.RefObject<HTMLSpanElement | null>, children: React.ReactNode) {
  const columnWidth = React.useContext(PagerColumnContext)
  const style = useTextStyle(labelRef)
  const chrome = React.useRef<number | null>(null)
  const [iconOnly, setIconOnly] = React.useState(false)

  React.useLayoutEffect(() => {
    const label = labelRef.current
    const button = label?.parentElement
    if (!label || !button || columnWidth === null || !style) return
    if (!iconOnly) {
      const box = getComputedStyle(button)
      const arrow = button.querySelector("svg")
      chrome.current =
        parseFloat(box.paddingLeft) +
        parseFloat(box.paddingRight) +
        parseFloat(box.borderLeftWidth) +
        parseFloat(box.borderRightWidth) +
        (parseFloat(box.columnGap) || 0) +
        (arrow ? parseFloat(getComputedStyle(arrow).width) : 0)
    }
    if (chrome.current === null) return
    setIconOnly(chrome.current + naturalWidth(label.textContent ?? "", style) > columnWidth)
  }, [labelRef, columnWidth, style, children, iconOnly])

  return iconOnly
}

/*
 * Pass `href` for a link, or omit it for a client-side button. Children name the destination.
 * A label too wide for its column hides visually, leaving the arrow and the label as its name.
 */
function PagerPrevious({ className, href, children, ...props }: PagerLinkProps) {
  const labelRef = React.useRef<HTMLSpanElement>(null)
  const iconOnly = useIconOnly(labelRef, children)

  return (
    <Button
      variant="ghost"
      size={children && !iconOnly ? "default" : "icon"}
      aria-label={children ? undefined : "Go to previous page"}
      render={href === undefined ? undefined : <a href={href} />}
      data-slot="pager-previous"
      className={cn("col-start-1 row-start-1 max-w-full min-w-0 justify-self-start", className)}
      {...props}
    >
      <HugeiconsIcon
        icon={ArrowLeft01Icon}
        aria-hidden
        strokeWidth={2}
        className={cn(
          arrowNudge,
          "rtl:-scale-x-100",
          "group-hover/button:-translate-x-0.5 group-focus-visible/button:-translate-x-0.5",
          "rtl:group-hover/button:translate-x-0.5 rtl:group-focus-visible/button:translate-x-0.5"
        )}
      />
      {children && (
        <span ref={labelRef} className={iconOnly ? "sr-only" : "truncate"}>
          {children}
        </span>
      )}
    </Button>
  )
}

function PagerNext({ className, href, children, ...props }: PagerLinkProps) {
  const labelRef = React.useRef<HTMLSpanElement>(null)
  const iconOnly = useIconOnly(labelRef, children)

  return (
    <Button
      variant="ghost"
      size={children && !iconOnly ? "default" : "icon"}
      aria-label={children ? undefined : "Go to next page"}
      render={href === undefined ? undefined : <a href={href} />}
      data-slot="pager-next"
      className={cn("col-start-3 row-start-1 max-w-full min-w-0 justify-self-end", className)}
      {...props}
    >
      {children && (
        <span ref={labelRef} className={iconOnly ? "sr-only" : "truncate"}>
          {children}
        </span>
      )}
      <HugeiconsIcon
        icon={ArrowRight01Icon}
        aria-hidden
        strokeWidth={2}
        className={cn(
          arrowNudge,
          "rtl:-scale-x-100",
          "group-hover/button:translate-x-0.5 group-focus-visible/button:translate-x-0.5",
          "rtl:group-hover/button:-translate-x-0.5 rtl:group-focus-visible/button:-translate-x-0.5"
        )}
      />
    </Button>
  )
}

function PagerIndicator({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="pager-indicator"
      className={cn("col-start-2 row-start-1 flex items-center", className)}
      {...props}
    />
  )
}

type PagerDotProps = (
  | (useRender.ComponentProps<"a"> & { href: string })
  | (useRender.ComponentProps<"button"> & { href?: undefined })
) & {
  isActive?: boolean
}

/*
 * One page in the indicator. Give it an `aria-label` naming the page. The current page's dot
 * stretches into a short accent bar.
 */
function PagerDot({ className, isActive = false, href, render, ...props }: PagerDotProps) {
  const link = href !== undefined

  return useRender({
    defaultTagName: link ? "a" : "button",
    render,
    props: {
      ...props,
      href,
      type: link ? undefined : "button",
      "data-slot": "pager-dot",
      "data-active": isActive || undefined,
      "aria-current": isActive ? "page" : props["aria-current"],
      className: cn(
        "group/pager-dot grid h-6 place-items-center rounded-sm px-1",
        "focus-ring outline-transparent focus-visible:outline-ring",
        className
      ),
      children: (
        <span
          aria-hidden
          className={cn(
            "block h-1.5 w-1.5 rounded-full bg-muted-foreground/40",
            "transition-[width,background-color] duration-base ease-out group-hover/pager-dot:bg-muted-foreground",
            "group-data-active/pager-dot:w-5 group-data-active/pager-dot:bg-accent"
          )}
        />
      ),
    },
  })
}

export { Pager, PagerPrevious, PagerNext, PagerIndicator, PagerDot, type PagerDotProps, type PagerLinkProps }
