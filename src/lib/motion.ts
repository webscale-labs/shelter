import { useReducedMotion } from "motion/react"

/** Whether the reader asked for reduced motion; `false` until motion can tell. */
export function usePrefersReducedMotion(): boolean {
  return useReducedMotion() ?? false
}
