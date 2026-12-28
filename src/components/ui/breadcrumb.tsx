"use client"

import * as React from "react"
import { useRender } from "@base-ui/react/use-render"
import { cn } from "@/lib/utils"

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

export {
  Breadcrumb,
  BreadcrumbList,
  BreadcrumbItem,
  BreadcrumbLink,
  BreadcrumbPage,
  BreadcrumbSeparator,
}
