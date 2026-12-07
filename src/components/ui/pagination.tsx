"use client"

import * as React from "react"
import { useRender } from "@base-ui/react/use-render"
import ArrowLeft01Icon from "@hugeicons/core-free-icons/ArrowLeft01Icon"
import ArrowRight01Icon from "@hugeicons/core-free-icons/ArrowRight01Icon"
import MoreHorizontalIcon from "@hugeicons/core-free-icons/MoreHorizontalIcon"
import { HugeiconsIcon } from "@hugeicons/react"
import { AnimatePresence, LayoutGroup, motion, useIsPresent, useReducedMotion } from "motion/react"

import { buttonVariants } from "@/components/ui/button"
import { Highlight } from "@/components/ui/highlight"
import { usePrefersReducedMotion } from "@/lib/motion"
import { cn, duration } from "@/lib/utils"

const ease = [0.23, 1, 0.32, 1] as const

// Each nav scopes its moving current-page fill and shares one hover box.
function Pagination({ className, children, ...props }: React.ComponentProps<"nav">) {
  const groupId = React.useId()

  return (
    <nav
      aria-label="Pagination"
      data-slot="pagination"
      className={cn(
        "relative isolate flex w-full items-center justify-center",
        "**:data-[slot=pagination-link]:hover:bg-transparent",
        className
      )}
      {...props}
    >
      <Highlight itemSelector="[data-slot=pagination-link]:not([aria-disabled=true])" />
      <LayoutGroup id={groupId}>{children}</LayoutGroup>
    </nav>
  )
}

// Equal slots keep the adjacent boundary controls still as the page window changes.
function PaginationContent({ className, children, ...props }: React.ComponentProps<"ul">) {
  return (
    <ul
      data-slot="pagination-content"
      className={cn(
        "flex max-w-full items-center gap-0.5 sm:gap-1 [&>li]:w-8 [&>li]:min-w-0",
        className
      )}
      {...props}
    >
      <AnimatePresence initial={false} mode="popLayout">
        {React.Children.toArray(children)}
      </AnimatePresence>
    </ul>
  )
}

// Key items by page. Leaving pages turn inert, and reduced motion keeps transitions to fades.
function PaginationItem({ ref, onLayoutAnimationComplete, ...props }: React.ComponentProps<typeof motion.li>) {
  const reduceMotion = usePrefersReducedMotion()
  const isPresent = useIsPresent()
  const itemRef = React.useRef<HTMLLIElement>(null)
  React.useImperativeHandle(ref, () => itemRef.current as HTMLLIElement, [])
  const hidden = reduceMotion ? { opacity: 0 } : { opacity: 0, scale: 0.6 }

  return (
    <motion.li
      ref={itemRef}
      data-slot="pagination-item"
      inert={!isPresent || undefined}
      layout={reduceMotion ? false : "position"}
      initial={hidden}
      animate={{ opacity: 1, scale: 1 }}
      exit={{ ...hidden, transition: { duration: duration("fast"), ease } }}
      transition={{ layout: { duration: duration("slow"), ease }, default: { duration: duration("base"), ease } }}
      onLayoutAnimationComplete={() => {
        // Refresh the hover box after a page moves under a resting pointer.
        itemRef.current?.dispatchEvent(new Event("scroll"))
        onLayoutAnimationComplete?.()
      }}
      {...props}
    />
  )
}

type PaginationLinkProps = (
  | (useRender.ComponentProps<"a"> & { href: string; disabled?: boolean })
  | (useRender.ComponentProps<"button"> & { href?: undefined })
) & {
  isActive?: boolean
  size?: "default" | "icon"
}

/**
 * Pass href for a link, or omit it for a native client-side button. The current page's fill
 * slides over from the previous page. Under reduced motion it moves at once.
 */
function PaginationLink({
  className,
  isActive = false,
  size = "icon",
  disabled = false,
  href,
  render,
  children,
  onClick,
  onClickCapture,
  onKeyDownCapture,
  ...props
}: PaginationLinkProps) {
  const reduceMotion = useReducedMotion()
  // A page on its way out of the window hands its fill to the new page straight away.
  const isPresent = useIsPresent()
  const link = href !== undefined
  const renderElement = React.isValidElement(render)
    ? render as React.ReactElement<{ children?: React.ReactNode; href?: string; tabIndex?: number; disabled?: boolean }>
    : null
  const content = renderElement?.props.children ?? children
  const linkChildren = (
    <>
      {content}
      {isActive && isPresent && (
        <motion.span
          aria-hidden
          data-slot="pagination-active"
          layoutId="pagination-active"
          transition={reduceMotion ? { duration: 0 } : { type: "tween", ease, duration: duration("slower") }}
          style={{ borderRadius: 4 }}
          className={cn(
            "pointer-events-none absolute inset-0 -z-10 rounded-sm border border-border bg-secondary",
            "group-hover/button:bg-secondary-hover"
          )}
        />
      )}
    </>
  )
  const linkRender = renderElement
    ? React.cloneElement(renderElement, {
        children: linkChildren,
        ...(disabled ? { href: undefined, tabIndex: -1, disabled: link ? undefined : true } : {}),
      })
    : render

  return useRender({
    defaultTagName: link ? "a" : "button",
    render: linkRender,
    props: {
      ...props,
      "data-slot": "pagination-link",
      "data-active": isActive || undefined,
      "aria-current": isActive ? "page" : props["aria-current"],
      "aria-disabled": disabled || undefined,
      href: disabled ? undefined : href,
      role: link && disabled ? "link" : props.role,
      type: link ? undefined : "button",
      disabled: link ? undefined : disabled,
      tabIndex: disabled ? -1 : props.tabIndex,
      className: cn(
        buttonVariants({ variant: "ghost", size }),
        "relative isolate",
        size === "icon" && "w-full min-w-0",
        isActive && "text-secondary-foreground",
        "aria-disabled:text-disabled-foreground",
        className
      ),
      children: linkChildren,
      onClick: (event: React.MouseEvent<HTMLAnchorElement & HTMLButtonElement>) => {
        if (disabled) {
          event.preventDefault()
          event.stopPropagation()
          return
        }
        onClick?.(event)
      },
      onClickCapture: (event: React.MouseEvent<HTMLAnchorElement & HTMLButtonElement>) => {
        if (disabled) {
          event.preventDefault()
          event.stopPropagation()
          return
        }
        onClickCapture?.(event)
      },
      onKeyDownCapture: (event: React.KeyboardEvent<HTMLAnchorElement & HTMLButtonElement>) => {
        if (disabled && (event.key === "Enter" || event.key === " ")) {
          event.preventDefault()
          event.stopPropagation()
          return
        }
        onKeyDownCapture?.(event)
      },
    },
  })
}

/*
 * Previous and Next nudge their arrow 2px toward where they lead on hover or keyboard focus.
 * In right-to-left text the arrows mirror and nudge the other way.
 */
const arrowNudge = "transition-[translate,var(--theme-color-properties)] duration-fast ease-out group-hover/button:duration-base group-focus-visible/button:duration-base"
const previousArrow = cn(
  arrowNudge,
  "rtl:-scale-x-100",
  "group-hover/button:-translate-x-0.5 group-focus-visible/button:-translate-x-0.5",
  "rtl:group-hover/button:translate-x-0.5 rtl:group-focus-visible/button:translate-x-0.5"
)
const nextArrow = cn(
  arrowNudge,
  "rtl:-scale-x-100",
  "group-hover/button:translate-x-0.5 group-focus-visible/button:translate-x-0.5",
  "rtl:group-hover/button:-translate-x-0.5 rtl:group-focus-visible/button:-translate-x-0.5"
)

function PaginationPrevious({ children, ...props }: PaginationLinkProps) {
  return (
    <PaginationLink aria-label="Go to previous page" size="icon" {...props}>
      {children ?? <HugeiconsIcon icon={ArrowLeft01Icon} aria-hidden strokeWidth={2} className={previousArrow} />}
    </PaginationLink>
  )
}

function PaginationNext({ children, ...props }: PaginationLinkProps) {
  return (
    <PaginationLink aria-label="Go to next page" size="icon" {...props}>
      {children ?? <HugeiconsIcon icon={ArrowRight01Icon} aria-hidden strokeWidth={2} className={nextArrow} />}
    </PaginationLink>
  )
}

function PaginationEllipsis({ className, ...props }: React.ComponentProps<"span">) {
  return (
    <span data-slot="pagination-ellipsis" className={cn("flex size-8 items-center justify-center text-muted-foreground", className)} {...props}>
      <HugeiconsIcon icon={MoreHorizontalIcon} aria-hidden strokeWidth={2} className="size-4" />
      <span className="sr-only">More pages</span>
    </span>
  )
}

type PaginationPage = number | "ellipsis-start" | "ellipsis-end"

/** Keeps a steady slot count and fills unused ellipsis space with nearby pages. */
function getPaginationPages(page: number, pageCount: number, siblings = 1): PaginationPage[] {
  if (!Number.isFinite(pageCount) || pageCount < 1) return []
  const count = Math.floor(pageCount)
  const current = Math.min(count, Math.max(1, Math.floor(page) || 1))
  const radius = Number.isFinite(siblings) ? Math.max(0, Math.floor(siblings)) : 1
  const slots = radius * 2 + 5
  if (count <= slots) {
    const pages: PaginationPage[] = []
    for (let value = 1; value <= count; value++) pages.push(value)
    return pages
  }

  const nearStart = current <= radius + 3
  const nearEnd = current >= count - radius - 2
  const start = nearStart ? 2 : nearEnd ? count - slots + 3 : current - radius
  const end = nearStart ? slots - 2 : nearEnd ? count - 1 : current + radius
  const pages: PaginationPage[] = [1]

  if (start > 2) pages.push("ellipsis-start")
  for (let value = start; value <= end; value++) pages.push(value)
  if (end < count - 1) pages.push("ellipsis-end")
  pages.push(count)
  return pages
}

export {
  Pagination,
  PaginationContent,
  PaginationItem,
  PaginationLink,
  PaginationPrevious,
  PaginationNext,
  PaginationEllipsis,
  getPaginationPages,
  type PaginationLinkProps,
  type PaginationPage,
}
