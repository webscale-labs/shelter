/* Tick02 geometry from HugeIcons. */
export const TICK_PATH = "M5 14L8.5 17.5L19 6.5"

/* The tick with a path length of 1, so `stroke-dasharray:1` and `stroke-dashoffset` draw it in. */
export function TickPath({ className }: { className?: string }) {
  return <path d={TICK_PATH} pathLength={1} className={className} />
}
