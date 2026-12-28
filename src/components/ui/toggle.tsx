"use client"
import { Toggle as TogglePrimitive } from "@base-ui/react/toggle"
import { cva, type VariantProps } from "class-variance-authority"

import { cn } from "@/lib/utils"

const toggleVariants = cva(
  [
    "group/toggle relative isolate inline-flex shrink-0 items-center justify-center gap-1.5 overflow-hidden whitespace-nowrap rounded-sm font-sans text-label select-none",
    "text-muted-foreground hover:bg-secondary hover:text-foreground data-pressed:text-foreground",
    "focus-ring outline-transparent focus-visible:outline-ring",
    "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
    "data-disabled:pointer-events-none data-disabled:text-disabled-foreground",
    "[&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4",
  ],
  {
    variants: {
      variant: {
        default: "bg-transparent",
        outline: "border border-border bg-background",
      },
      size: {
        sm: "h-7 min-w-7 px-1.5 text-caption [&_svg:not([class*='size-'])]:size-3.5",
        default: "h-8 min-w-8 px-2",
        lg: "h-9 min-w-9 px-2.5",
      },
    },
    defaultVariants: {
      variant: "default",
      size: "default",
    },
  }
)

/*
 * The pressed fill is a disc three times the toggle's width, centred where the pointer went
 * down, or in the middle for a key press. Pressing grows it from a quarter of its size, so
 * the fill swells out from that point and covers the toggle. Releasing fades it in place,
 * and the disc shrinks back only after the fade, ready for the next press.
 *
 * Opacity comes first in each transition list, so under reduced motion the fill still fades
 * while the swell snaps. The disc stays full size there, so it never shrinks mid-fade.
 */
const fillTransition = [
  "[transition:opacity_var(--duration-base)_var(--ease-out),scale_0s_linear_var(--duration-base),background-color_var(--theme-color-duration)_var(--ease-out)]",
  "group-data-pressed/toggle:[transition:opacity_var(--duration-fast)_var(--ease-out),scale_var(--duration-slow)_var(--ease-out),background-color_var(--theme-color-duration)_var(--ease-out)]",
]

function Toggle({
  className,
  variant,
  size,
  children,
  onPointerDown,
  onKeyDown,
  ...props
}: Omit<TogglePrimitive.Props, "className"> & VariantProps<typeof toggleVariants> & { className?: string }) {
  return (
    <TogglePrimitive
      data-slot="toggle"
      data-variant={variant ?? "default"}
      data-size={size ?? "default"}
      className={cn(toggleVariants({ variant, size }), className)}
      onPointerDown={(event) => {
        onPointerDown?.(event)
        const target = event.currentTarget
        const rect = target.getBoundingClientRect()
        target.style.setProperty("--toggle-press-x", `${event.clientX - rect.left}px`)
        target.style.setProperty("--toggle-press-y", `${event.clientY - rect.top}px`)
      }}
      onKeyDown={(event) => {
        onKeyDown?.(event)
        event.currentTarget.style.removeProperty("--toggle-press-x")
        event.currentTarget.style.removeProperty("--toggle-press-y")
      }}
      {...props}
    >
      <span
        aria-hidden
        data-slot="toggle-fill"
        className={cn(
          "pointer-events-none absolute top-[var(--toggle-press-y,50%)] left-[var(--toggle-press-x,50%)] -z-10 aspect-square w-[300%] -translate-1/2 rounded-full bg-secondary-hover",
          "scale-25 opacity-0 group-data-pressed/toggle:scale-100 group-data-pressed/toggle:opacity-100 motion-reduce:scale-100",
          fillTransition
        )}
      />
      {children}
    </TogglePrimitive>
  )
}

export { Toggle }
