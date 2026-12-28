import type * as React from "react"

/* Tick02 geometry from HugeIcons. */
export const TICK_PATH = "M5 14L8.5 17.5L19 6.5"

/* The tick with a path length of 1, so `stroke-dasharray:1` and `stroke-dashoffset` draw it in. */
export function TickPath({ className }: { className?: string }) {
  return <path d={TICK_PATH} pathLength={1} className={className} />
}

/** The frame of a HugeIcons glyph whose strokes are drawn here, so that they can move. */
export function StrokeSvg({ strokeWidth = 2, ...props }: React.ComponentProps<"svg">) {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth={strokeWidth}
      strokeLinecap="round"
      strokeLinejoin="round"
      {...props}
    />
  )
}
