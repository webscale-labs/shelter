"use client"

import * as React from "react"

import { cn } from "@/lib/utils"

function Skeleton({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="skeleton"
      aria-hidden="true"
      className={cn(
        "relative overflow-hidden rounded-sm bg-secondary",
        "after:absolute after:inset-0 after:animate-shimmer",
        // The sweep follows the reading direction.
        "rtl:after:[animation-direction:reverse]",
        "after:bg-[linear-gradient(90deg,transparent,var(--secondary-hover),transparent)]",
        "motion-reduce:after:hidden",
        className
      )}
      {...props}
    />
  )
}

/**
 * Shows `fallback` while `loading`, then crossfades to `children`. The content takes the
 * fallback's place in flow at once, so the layout settles on the real size. The fallback
 * fades out on top of it and unmounts when its fade ends.
 */
function SkeletonSwap({
  loading,
  fallback,
  className,
  children,
  ...props
}: React.ComponentProps<"div"> & {
  loading: boolean
  fallback: React.ReactNode
}) {
  const [fading, setFading] = React.useState(false)
  const [wasLoading, setWasLoading] = React.useState(loading)
  if (loading !== wasLoading) {
    setWasLoading(loading)
    setFading(!loading)
  }

  return (
    <div data-slot="skeleton-swap" aria-busy={loading || undefined} className={cn("relative", className)} {...props}>
      {/* Distinct keys make the content mount fresh, so its starting style applies. */}
      {loading ? (
        <React.Fragment key="fallback">{fallback}</React.Fragment>
      ) : (
        <div
          key="content"
          data-slot="skeleton-swap-content"
          className={cn("transition-[opacity,var(--theme-color-properties)] duration-slow ease-out", fading && "starting:opacity-0")}
        >
          {children}
        </div>
      )}
      {fading && (
        <div
          aria-hidden
          data-slot="skeleton-swap-fallback"
          className="pointer-events-none absolute inset-0 overflow-hidden opacity-0 transition-[opacity,var(--theme-color-properties)] duration-slow ease-in starting:opacity-100"
          onTransitionEnd={(event) => {
            if (event.target === event.currentTarget && event.propertyName === "opacity") setFading(false)
          }}
          onTransitionCancel={(event) => {
            if (event.target === event.currentTarget && event.propertyName === "opacity") setFading(false)
          }}
        >
          {fallback}
        </div>
      )}
    </div>
  )
}

export { Skeleton, SkeletonSwap }
