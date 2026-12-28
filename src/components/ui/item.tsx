"use client"

import * as React from "react"
import { useRender } from "@base-ui/react/use-render"
import ArrowRight01Icon from "@hugeicons/core-free-icons/ArrowRight01Icon"
import { HugeiconsIcon } from "@hugeicons/react"
import { cva, type VariantProps } from "class-variance-authority"

import { Highlight } from "@/components/ui/highlight"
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

function ItemDescription({ className, ...props }: React.ComponentProps<"p">) {
  return (
    <p
      data-slot="item-description"
      className={cn(
        "line-clamp-2 text-caption text-muted-foreground [&>a]:underline [&>a]:underline-offset-4 [&>a:hover]:text-accent",
        className
      )}
      {...props}
    />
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
  ItemTitle,
  ItemDescription,
}
