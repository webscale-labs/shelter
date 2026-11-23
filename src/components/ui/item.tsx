"use client"

import * as React from "react"
import { flushSync } from "react-dom"
import { useRender } from "@base-ui/react/use-render"
import ArrowRight01Icon from "@hugeicons/core-free-icons/ArrowRight01Icon"
import { HugeiconsIcon } from "@hugeicons/react"
import { cva, type VariantProps } from "class-variance-authority"
import { useReducedMotion } from "motion/react"

import { CollapsibleChevron } from "@/components/ui/collapsible"
import { Highlight } from "@/components/ui/highlight"
import { lineStats, textHeight, useContentWidth, useFontsVersion, useTextStyle } from "@/lib/text-layout"
import { cn } from "@/lib/utils"

/*
 * The outline group draws one bordered container and hairlines between
 * adjacent rows, so the rows inside drop their own border and radius.
 * Link and button rows share one hover box that glides between them.
 * Rows may sit directly inside or inside AnimatedList's wrappers.
 */
const itemGroupVariants = cva("group/item-group relative isolate flex flex-col", {
  variants: {
    variant: {
      default: "gap-2",
      outline: [
        "overflow-hidden rounded-md border bg-card",
        "*:data-[slot=item]:rounded-none *:data-[slot=item]:border-0",
        "[&>[data-slot=item]+[data-slot=item]]:border-t [&>[data-slot=item]+[data-slot=item]]:border-border",
        "[&>[data-slot=animated-list-item]>[data-slot=item]]:rounded-none [&>[data-slot=animated-list-item]>[data-slot=item]]:border-0",
        "[&>[data-slot=animated-list-item]+[data-slot=animated-list-item]]:border-t [&>[data-slot=animated-list-item]+[data-slot=animated-list-item]]:border-border",
      ],
    },
  },
  defaultVariants: {
    variant: "default",
  },
})

function ItemGroup({
  className,
  variant,
  children,
  ...props
}: React.ComponentProps<"div"> & VariantProps<typeof itemGroupVariants>) {
  return (
    <div
      role="list"
      data-slot="item-group"
      data-variant={variant}
      className={cn(itemGroupVariants({ variant }), className)}
      {...props}
    >
      <Highlight
        itemSelector="a[data-slot=item], button[data-slot=item]"
        className={cn("bg-secondary/60", variant === "outline" ? "rounded-none" : "rounded-md")}
      />
      {children}
    </div>
  )
}

function ItemSeparator({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      role="separator"
      aria-orientation="horizontal"
      data-slot="item-separator"
      className={cn("h-px shrink-0 bg-border", className)}
      {...props}
    />
  )
}

const itemVariants = cva(
  [
    "group/item flex flex-wrap items-center rounded-md border border-transparent text-label text-foreground",
    "focus-ring outline-transparent focus-visible:outline-ring",
    "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
    "[:is(a,button)&]:not-in-data-[slot=item-group]:hover:bg-secondary/60",
  ],
  {
    variants: {
      variant: {
        default: "bg-transparent",
        outline: "border-border",
        muted: "bg-muted",
      },
      size: {
        default: "gap-3 px-3 py-2.5",
        sm: "gap-2.5 px-3 py-2",
      },
    },
    defaultVariants: {
      variant: "default",
      size: "default",
    },
  }
)

function Item({
  className,
  variant = "default",
  size = "default",
  render,
  ...props
}: useRender.ComponentProps<"div"> & VariantProps<typeof itemVariants>) {
  return useRender({
    defaultTagName: "div",
    render,
    props: {
      "data-slot": "item",
      "data-variant": variant,
      "data-size": size,
      className: cn(itemVariants({ variant, size }), className),
      ...props,
    },
  })
}

const itemMediaVariants = cva(
  [
    "flex shrink-0 items-center justify-center gap-2",
    "group-has-data-[slot=item-description]/item:translate-y-px group-has-data-[slot=item-description]/item:self-start",
    "[&_svg]:pointer-events-none [&_svg]:shrink-0",
  ],
  {
    variants: {
      variant: {
        default: "bg-transparent",
        icon: "size-8 rounded-sm border bg-secondary text-foreground [&_svg:not([class*='size-'])]:size-4",
        avatar: "size-8 overflow-hidden rounded-full [&_img]:size-full [&_img]:object-cover",
      },
    },
    defaultVariants: {
      variant: "default",
    },
  }
)

function ItemMedia({
  className,
  variant = "default",
  ...props
}: React.ComponentProps<"div"> & VariantProps<typeof itemMediaVariants>) {
  return (
    <div
      data-slot="item-media"
      data-variant={variant}
      className={cn(itemMediaVariants({ variant }), className)}
      {...props}
    />
  )
}

function ItemContent({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="item-content"
      className={cn(
        "flex min-w-0 flex-1 flex-col gap-0.5 [&+[data-slot=item-content]]:flex-none",
        className
      )}
      {...props}
    />
  )
}

function ItemTitle({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="item-title"
      className={cn(
        "flex w-fit min-w-0 flex-wrap items-center gap-x-2 gap-y-1 text-label font-bold",
        className
      )}
      {...props}
    />
  )
}

const descriptionClassName =
  "text-caption text-muted-foreground [&>a]:underline [&>a]:underline-offset-4 [&>a:hover]:text-accent"

/*
 * `expandable` adds a "Show more" toggle when the text runs past its two clamped lines at the
 * current width. pretext predicts the wrap before paint, so the toggle appears only when needed
 * and the height animates to the known full height. Measuring needs plain text children, so
 * other children render clamped without a toggle.
 */
function ItemDescription({
  className,
  expandable = false,
  ...props
}: React.ComponentProps<"p"> & { expandable?: boolean }) {
  if (expandable) return <ExpandableItemDescription className={className} {...props} />

  return (
    <p
      data-slot="item-description"
      className={cn("line-clamp-2", descriptionClassName, className)}
      {...props}
    />
  )
}

const CLAMP_LINES = 2

/* Joins string and number children, or returns null when any child is an element. */
function plainText(children: React.ReactNode): string | null {
  if (typeof children === "string" || typeof children === "number") return String(children)
  if (!Array.isArray(children)) return null
  let text = ""
  for (const child of children) {
    if (typeof child !== "string" && typeof child !== "number") return null
    text += child
  }
  return text
}

/*
 * The text clamps while collapsed and at rest. A toggle drops the clamp, pins the current height
 * and transitions it to the predicted target, then clears it on `transitionend`. Collapsing keeps
 * the lines unclamped until the height lands, so the ellipsis appears only at the end.
 */
function ExpandableItemDescription({ className, children, id, ...props }: React.ComponentProps<"p">) {
  const textRef = React.useRef<HTMLParagraphElement>(null)
  const generatedId = React.useId()
  const textId = id ?? generatedId
  const reduceMotion = useReducedMotion() ?? false
  const fontsVersion = useFontsVersion()
  const style = useTextStyle(textRef)
  const text = plainText(children)
  const width = useContentWidth(textRef)

  const [expanded, setExpanded] = React.useState(false)
  const [animating, setAnimating] = React.useState(false)
  const transition = React.useRef<{ from: string; to: number } | null>(null)

  const overflows = React.useMemo(
    () => text !== null && style !== null && width !== null && lineStats(text, style, width).lineCount > CLAMP_LINES,
    [text, style, width, fontsVersion]
  )

  React.useLayoutEffect(() => {
    const element = textRef.current
    const next = transition.current
    if (!element || !next) return
    transition.current = null
    element.style.height = next.from
    element.getBoundingClientRect()
    element.style.height = `${next.to}px`
  }, [expanded])

  const toggle = (event: React.MouseEvent<HTMLButtonElement>) => {
    // The row may be a link or button itself; the toggle must not activate it.
    event.preventDefault()
    event.stopPropagation()

    const element = textRef.current
    const next = !expanded
    setExpanded(next)
    if (reduceMotion || !element || text === null || !style || width === null) return
    const from = getComputedStyle(element).height
    const to = next ? textHeight(text, style, width) : CLAMP_LINES * style.lineHeight
    if (parseFloat(from) === to) return
    transition.current = { from, to }
    setAnimating(true)
  }

  const settle = (event: React.TransitionEvent<HTMLParagraphElement>) => {
    if (event.target !== event.currentTarget || event.propertyName !== "height") return

    // The clamp returns in the same frame the pinned height goes, so the collapsed text never flashes full.
    const element = event.currentTarget
    flushSync(() => setAnimating(false))
    element.style.height = ""
  }

  return (
    <div data-slot="item-description-expandable" className="flex min-w-0 flex-col gap-0.5">
      <p
        ref={textRef}
        id={textId}
        data-slot="item-description"
        data-expanded={expanded || undefined}
        className={cn(
          expanded || animating ? "overflow-hidden" : "line-clamp-2",
          animating && "transition-[height] ease-out",
          expanded ? "duration-slow" : "duration-base",
          descriptionClassName,
          className
        )}
        onTransitionEnd={settle}
        {...props}
      >
        {children}
      </p>
      {overflows && (
        <button
          type="button"
          data-slot="item-description-toggle"
          data-panel-open={expanded ? "" : undefined}
          aria-expanded={expanded}
          aria-controls={textId}
          onClick={toggle}
          className={cn(
            "group/collapsible-trigger inline-flex self-start items-center gap-1 rounded-sm text-caption font-bold text-muted-foreground hover:text-foreground",
            "focus-ring outline-transparent focus-visible:outline-ring",
            "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out"
          )}
        >
          {expanded ? "Show less" : "Show more"}
          <CollapsibleChevron variant="expand" className="size-3.5" />
        </button>
      )}
    </div>
  )
}

function ItemActions({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="item-actions"
      className={cn("flex shrink-0 items-center gap-2", className)}
      {...props}
    />
  )
}

function ItemHeader({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="item-header"
      className={cn("flex basis-full items-center justify-between gap-2", className)}
      {...props}
    />
  )
}

function ItemFooter({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="item-footer"
      className={cn("flex basis-full items-center justify-between gap-2", className)}
      {...props}
    />
  )
}

/*
 * The chevron trails a link or button row and nudges 2px toward the inline end while
 * the row is hovered or keyboard-focused, like a submenu trigger's chevron. It mirrors
 * in right-to-left text.
 */
function ItemChevron({ className, ...props }: Omit<React.ComponentProps<typeof HugeiconsIcon>, "icon">) {
  return (
    <HugeiconsIcon
      data-slot="item-chevron"
      aria-hidden
      icon={ArrowRight01Icon}
      strokeWidth={2}
      className={cn(
        "size-4 shrink-0 text-muted-foreground transition-[translate,var(--theme-color-properties)] duration-fast ease-out rtl:-scale-x-100",
        "group-hover/item:translate-x-0.5 group-hover/item:duration-base",
        "group-focus-visible/item:translate-x-0.5 group-focus-visible/item:duration-base",
        "rtl:group-hover/item:-translate-x-0.5 rtl:group-focus-visible/item:-translate-x-0.5",
        className
      )}
      {...props}
    />
  )
}

export {
  Item,
  ItemMedia,
  ItemContent,
  ItemActions,
  ItemChevron,
  ItemGroup,
  ItemSeparator,
  ItemTitle,
  ItemDescription,
  ItemHeader,
  ItemFooter,
  itemVariants,
  itemGroupVariants,
  itemMediaVariants,
}
