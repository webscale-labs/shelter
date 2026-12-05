"use client"

import * as React from "react"
import { useRender } from "@base-ui/react/use-render"

import { cn } from "@/lib/utils"

/*
 * Long-form text on the Dogwoman type ramp. Headings set in Roboto Slab, running text in Inika
 * and code in Roboto Mono. Spacing uses logical sides, so lists and quotes flip under `dir="rtl"`.
 * Each part leaves its top margin off when it comes first, so it sits flush in a card.
 */

function TypographyH1({ className, ...props }: React.ComponentProps<"h1">) {
  return (
    <h1
      data-slot="typography-h1"
      className={cn("scroll-m-20 font-display text-title text-balance text-foreground", className)}
      {...props}
    />
  )
}

function TypographyH2({ className, ...props }: React.ComponentProps<"h2">) {
  return (
    <h2
      data-slot="typography-h2"
      className={cn(
        "mt-10 scroll-m-20 border-b pb-2 font-display text-tagline font-light tracking-tight text-foreground first:mt-0",
        className
      )}
      {...props}
    />
  )
}

function TypographyH3({ className, ...props }: React.ComponentProps<"h3">) {
  return (
    <h3
      data-slot="typography-h3"
      className={cn("mt-8 scroll-m-20 font-display text-lead text-foreground first:mt-0", className)}
      {...props}
    />
  )
}

function TypographyH4({ className, ...props }: React.ComponentProps<"h4">) {
  return (
    <h4
      data-slot="typography-h4"
      className={cn("mt-6 scroll-m-20 font-display text-tab text-foreground first:mt-0", className)}
      {...props}
    />
  )
}

function TypographyP({ className, ...props }: React.ComponentProps<"p">) {
  return (
    <p
      data-slot="typography-p"
      className={cn("text-body text-pretty text-foreground not-first:mt-4", className)}
      {...props}
    />
  )
}

function TypographyLead({ className, ...props }: React.ComponentProps<"p">) {
  return (
    <p
      data-slot="typography-lead"
      className={cn("text-lead text-pretty text-muted-foreground", className)}
      {...props}
    />
  )
}

function TypographyLarge({ className, ...props }: React.ComponentProps<"div">) {
  return <div data-slot="typography-large" className={cn("text-tab font-bold text-foreground", className)} {...props} />
}

function TypographySmall({ className, ...props }: React.ComponentProps<"small">) {
  return (
    <small data-slot="typography-small" className={cn("text-label font-bold text-foreground", className)} {...props} />
  )
}

function TypographyMuted({ className, ...props }: React.ComponentProps<"p">) {
  return <p data-slot="typography-muted" className={cn("text-label text-muted-foreground", className)} {...props} />
}

/* Inika has no italic, so a quote reads through its accent rule and muted color instead. */
function TypographyBlockquote({ className, ...props }: React.ComponentProps<"blockquote">) {
  return (
    <blockquote
      data-slot="typography-blockquote"
      className={cn("mt-6 border-s-2 border-accent ps-4 text-body text-muted-foreground first:mt-0", className)}
      {...props}
    />
  )
}

function TypographyList({ className, ...props }: React.ComponentProps<"ul">) {
  return (
    <ul
      data-slot="typography-list"
      className={cn(
        "my-4 ms-6 list-disc text-body text-foreground marker:text-muted-foreground [&>li]:mt-2 [&>li]:ps-1",
        className
      )}
      {...props}
    />
  )
}

function TypographyInlineCode({ className, ...props }: React.ComponentProps<"code">) {
  return (
    <code
      data-slot="typography-inline-code"
      className={cn(
        "relative rounded-sm bg-secondary px-[0.3em] py-[0.15em] font-mono text-[0.875em] text-foreground",
        className
      )}
      {...props}
    />
  )
}

/*
 * A link inside running text. It draws its underline in from the start on hover, like `link`
 * buttons, so give it plain text children or wrap rich ones in
 * `<span data-slot="link-underline-text">`. Pass `render` for a router link.
 */
function TypographyLink({ className, render, children, ...props }: useRender.ComponentProps<"a">) {
  return useRender({
    defaultTagName: "a",
    render,
    props: {
      ...props,
      "data-slot": "typography-link",
      className: cn(
        "link-underline rounded-[2px] text-accent outline-2 outline-offset-1 outline-transparent",
        "transition-[outline-color,var(--theme-color-properties)] duration-base ease-out focus-visible:outline-ring",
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
    },
  })
}

/*
 * A bordered table for reference data inside prose. Pass plain `thead`, `tbody`, `tr`, `th` and
 * `td` children. Cells follow their `align` attribute and alternate rows take a light fill.
 */
function TypographyTable({ className, ...props }: React.ComponentProps<"table">) {
  return (
    <div data-slot="typography-table-container" className="my-6 w-full overflow-x-auto first:mt-0">
      <table
        data-slot="typography-table"
        className={cn(
          "w-full border-collapse text-label text-foreground",
          "[&_th]:border [&_th]:px-3 [&_th]:py-2 [&_th]:text-start [&_th]:font-bold",
          "[&_td]:border [&_td]:px-3 [&_td]:py-2 [&_td]:text-start",
          "[&_[align=center]]:text-center [&_[align=right]]:text-right [&_[align=left]]:text-left",
          "[&_tbody_tr:nth-child(even)]:bg-secondary/50",
          className
        )}
        {...props}
      />
    </div>
  )
}

export {
  TypographyH1,
  TypographyH2,
  TypographyH3,
  TypographyH4,
  TypographyP,
  TypographyLead,
  TypographyLarge,
  TypographySmall,
  TypographyMuted,
  TypographyBlockquote,
  TypographyList,
  TypographyInlineCode,
  TypographyLink,
  TypographyTable,
}
