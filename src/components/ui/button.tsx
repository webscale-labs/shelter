"use client"

import * as React from "react"
import { useRender } from "@base-ui/react/use-render"
import Loading03Icon from "@hugeicons/core-free-icons/Loading03Icon"
import { HugeiconsIcon } from "@hugeicons/react"
import { cva, type VariantProps } from "class-variance-authority"

import { cn, followPress } from "@/lib/utils"

/* Fill variants flash green on success. `!` beats their hover fill. */
const successFill =
  "data-[status=success]:border-success! data-[status=success]:bg-success! data-[status=success]:text-success-foreground!"

/*
 * Text buttons shrink slightly while pressed, and let go while the pointer is off them, where
 * releasing won't click. Icon buttons stay still, because a scale that small only resamples the
 * glyph and makes it wobble. A loading button doesn't press. While pressed, `press-hit` keeps the
 * unscaled box clickable, so a release at the very edge still clicks.
 */
const pressScale = [
  "active:not-aria-[haspopup]:not-data-press-off:not-data-[status=loading]:scale-[0.985]",
  "not-aria-[haspopup]:not-data-[status=loading]:press-hit-[0.985]",
]

const buttonVariants = cva(
  [
    "group/button inline-flex shrink-0 cursor-pointer items-center justify-center gap-1.5 whitespace-nowrap rounded-sm font-sans text-label select-none",
    "focus-ring outline-transparent",
    "transition-[var(--theme-color-properties),outline-width,outline-offset,scale] duration-base ease-out",
    "data-[status=loading]:cursor-progress",
    "data-[status=error]:animate-shake",
    "disabled:pointer-events-none aria-disabled:pointer-events-none",
    "[&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4",
  ],
  {
    variants: {
      variant: {
        primary: [
          "bg-primary text-primary-foreground hover:bg-primary-hover",
          "focus-visible:outline-ring-primary",
          "disabled:bg-disabled disabled:text-disabled-foreground",
          successFill,
        ],
        accent: [
          "bg-accent text-accent-foreground hover:bg-accent-hover",
          "focus-visible:outline-ring-accent",
          "disabled:bg-disabled disabled:text-disabled-foreground",
          successFill,
        ],
        secondary: [
          "border border-border bg-secondary text-secondary-foreground hover:bg-secondary-hover",
          "focus-visible:outline-ring",
          "disabled:bg-disabled disabled:text-disabled-foreground",
          successFill,
        ],
        ghost: [
          "text-foreground hover:bg-secondary aria-expanded:bg-secondary",
          "focus-visible:outline-ring",
          "disabled:text-disabled-foreground",
          successFill,
        ],
        destructive: [
          "bg-destructive text-destructive-foreground hover:bg-destructive-hover",
          "focus-visible:outline-ring-destructive",
          "disabled:bg-disabled disabled:text-disabled-foreground",
          successFill,
        ],
        link: [
          "h-auto! px-0! text-accent link-underline",
          "focus-visible:outline-ring active:scale-100",
          "disabled:text-disabled-foreground",
          "data-[status=success]:text-success",
        ],
      },
      size: {
        sm: ["h-7 px-2.5 text-caption [&_svg:not([class*='size-'])]:size-3.5", pressScale],
        default: ["h-8 px-3", pressScale],
        lg: ["h-9 px-4 text-body", pressScale],
        xl: ["h-10 px-4", pressScale],
        "icon-sm": "size-7 [&_svg:not([class*='size-'])]:size-3.5",
        icon: "size-8",
        "icon-lg": "size-9 [&_svg:not([class*='size-'])]:size-5",
        "icon-xl": "size-10 [&_svg:not([class*='size-'])]:size-5",
      },
    },
    defaultVariants: {
      variant: "primary",
      size: "default",
    },
  }
)

type ButtonStatus = "idle" | "loading" | "success" | "error"

const swap = "col-start-1 row-start-1 transition-[opacity,scale,filter,var(--theme-color-properties)] duration-base ease-out"

/*
 * Wraps each text child of a `link` button for `link-underline`. The outer span is the flex item,
 * so the inner span stays inline and its stroke follows wrapped lines.
 */
function underlineText(children: React.ReactNode) {
  return React.Children.map(children, (child) =>
    typeof child === "string" || typeof child === "number" ? (
      <span data-slot="button-text">
        <span data-slot="link-underline-text">{child}</span>
      </span>
    ) : (
      child
    )
  )
}

/*
 * The label, spinner and check share one grid cell. The label stays in flow while hidden,
 * so the button keeps its width through every state.
 */
function ButtonStatusContent({ children }: { children: React.ReactNode }) {
  return (
    <span data-slot="button-status" className="grid place-items-center">
      <span
        data-slot="button-label"
        className={cn(
          swap,
          "inline-flex items-center gap-1.5",
          "group-data-[status=loading]/button:opacity-0 group-data-[status=loading]/button:scale-80 group-data-[status=loading]/button:blur-[2px]",
          "group-data-[status=success]/button:opacity-0 group-data-[status=success]/button:scale-80 group-data-[status=success]/button:blur-[2px]"
        )}
      >
        {children}
      </span>
      <span
        aria-hidden
        className={cn(
          swap,
          "inline-flex opacity-0 scale-80 blur-[2px]",
          "group-data-[status=loading]/button:opacity-100 group-data-[status=loading]/button:scale-100 group-data-[status=loading]/button:blur-[0px]"
        )}
      >
        <HugeiconsIcon data-slot="spinner" icon={Loading03Icon} strokeWidth={2} className="animate-spin" />
      </span>
      <span aria-hidden className={cn(swap, "inline-flex opacity-0 group-data-[status=success]/button:opacity-100")}>
        {/* One stroke normalised to `pathLength="1"`, so the dash offset draws it, as in Checkbox. */}
        <svg
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth={2.5}
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          <path
            d="M5 14L8.5 17.5L19 6.5"
            pathLength={1}
            className={cn(
              "[stroke-dasharray:1] [stroke-dashoffset:1] transition-[stroke-dashoffset,var(--theme-color-properties)] duration-draw ease-out",
              "group-data-[status=success]/button:[stroke-dashoffset:0] group-data-[status=success]/button:delay-draw"
            )}
          />
        </svg>
      </span>
    </span>
  )
}

/**
 * `status` swaps the label for a spinner while loading, draws a check and flashes green on
 * success, and shakes on error. Pass it from the first render, even as `"idle"`, so the label
 * is wrapped once and never remounts. A new shake needs `status` to leave `"error"` first.
 */
function Button({
  className,
  variant,
  size,
  status,
  render,
  children,
  onClick,
  onPointerDown,
  ...props
}: useRender.ComponentProps<"button"> &
  VariantProps<typeof buttonVariants> & {
    status?: ButtonStatus
  }) {
  const loading = status === "loading"
  const content = variant === "link" ? underlineText(children) : children

  return useRender({
    defaultTagName: "button",
    render,
    props: {
      "data-slot": "button",
      "data-variant": variant,
      "data-size": size,
      "data-status": status,
      "aria-busy": loading || undefined,
      className: cn(buttonVariants({ variant, size, className })),
      onPointerDown: (event: React.PointerEvent<HTMLButtonElement>) => {
        onPointerDown?.(event)
        followPress(event)
      },
      // A loading button stays focusable but ignores clicks, including Enter and form submits.
      onClick: (event: React.MouseEvent<HTMLButtonElement>) => {
        if (loading) {
          event.preventDefault()
          return
        }
        onClick?.(event)
      },
      children: status === undefined ? content : <ButtonStatusContent>{content}</ButtonStatusContent>,
      ...props,
    },
  })
}

export { Button, buttonVariants, type ButtonStatus }
