"use client"

import { Checkbox as CheckboxPrimitive } from "@base-ui/react/checkbox"

import { cn, followPress } from "@/lib/utils"

/*
 * Each mark is one stroke normalised to `pathLength="1"`, so the dash offset draws it.
 * Entering waits for the box fill, then draws; leaving retracts and fades together.
 */
const markClassName =
  "[stroke-dasharray:1] [stroke-dashoffset:1] opacity-0 transition-[stroke-dashoffset,opacity,var(--theme-color-properties)] duration-fast ease-out"

function Checkbox({
  className,
  onPointerDown,
  ...props
}: Omit<CheckboxPrimitive.Root.Props, "className"> & { className?: string }) {
  return (
    <CheckboxPrimitive.Root
      data-slot="checkbox"
      onPointerDown={(event) => {
        onPointerDown?.(event)
        followPress(event)
      }}
      className={cn(
        "peer group/checkbox inline-flex size-4 shrink-0 items-center justify-center rounded-sm border border-input bg-background text-primary-foreground",
        "focus-ring outline-transparent focus-visible:outline-ring",
        "transition-[var(--theme-color-properties),outline-width,outline-offset,scale] duration-base ease-out active:not-data-press-off:not-data-disabled:scale-90 not-data-disabled:press-hit-[0.9]",
        "data-checked:not-data-disabled:border-primary data-checked:not-data-disabled:bg-primary data-checked:focus-visible:outline-ring-primary",
        "data-indeterminate:not-data-disabled:border-primary data-indeterminate:not-data-disabled:bg-primary data-indeterminate:focus-visible:outline-ring-primary",
        "aria-invalid:outline-destructive",
        "data-disabled:cursor-not-allowed data-disabled:border-disabled data-disabled:bg-disabled data-disabled:text-disabled-foreground",
        className
      )}
      {...props}
    >
      {/* Always mounted so the mark can animate out as well as in. */}
      <CheckboxPrimitive.Indicator
        keepMounted
        data-slot="checkbox-indicator"
        className="pointer-events-none grid place-items-center"
      >
        <svg
          aria-hidden
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth={2.5}
          strokeLinecap="round"
          strokeLinejoin="round"
          className="size-3"
        >
          {/* Tick02 and MinusSign geometry from HugeIcons; the minus draws from the inline start. */}
          <path
            d="M5 14L8.5 17.5L19 6.5"
            pathLength={1}
            className={cn(
              markClassName,
              "group-data-checked/checkbox:[stroke-dashoffset:0] group-data-checked/checkbox:opacity-100",
              "group-data-checked/checkbox:delay-draw group-data-checked/checkbox:duration-[var(--duration-draw),calc(var(--duration-draw)/3)]"
            )}
          />
          <path
            d="M4 12L20 12"
            pathLength={1}
            className={cn(
              markClassName,
              "origin-center [transform-box:fill-box] rtl:-scale-x-100",
              "group-data-indeterminate/checkbox:[stroke-dashoffset:0] group-data-indeterminate/checkbox:opacity-100",
              "group-data-indeterminate/checkbox:delay-draw group-data-indeterminate/checkbox:duration-[var(--duration-draw),calc(var(--duration-draw)/3)]"
            )}
          />
        </svg>
      </CheckboxPrimitive.Indicator>
    </CheckboxPrimitive.Root>
  )
}

export { Checkbox }
