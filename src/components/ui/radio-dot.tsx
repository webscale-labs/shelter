"use client"

import * as React from "react"
import { motion, useReducedMotion } from "motion/react"

import { cn, duration } from "@/lib/utils"

/** What a radio group tells its dots. `enterFromEmpty`: its latest pick is its first one. */
export const RadioDotContext = React.createContext<{ value: unknown; dotId: string; enterFromEmpty: boolean }>({
  value: null,
  dotId: "radio-group",
  enterFromEmpty: false,
})

const dotSpring = { type: "spring", stiffness: 500, damping: 32, mass: 0.6 } as const

const dotEase = [0.23, 1, 0.32, 1] as const

/*
 * One dot per group, shared through `layoutId`, so a new selection springs over from the old one.
 * A first selection has nothing to travel from, so it scales in instead.
 */
export function RadioDot({ value, slot, className }: { value: unknown; slot: string; className: string }) {
  const group = React.useContext(RadioDotContext)
  const reduceMotion = useReducedMotion()

  if (group.value !== value) return null

  return (
    <motion.span
      aria-hidden
      data-slot={slot}
      layoutId={`${group.dotId}-dot`}
      initial={group.enterFromEmpty ? (reduceMotion ? { opacity: 0 } : { opacity: 0, scale: 0.5 }) : false}
      animate={{ opacity: 1, scale: 1 }}
      transition={{ layout: reduceMotion ? { duration: 0 } : dotSpring, default: { duration: duration("base"), ease: dotEase } }}
      className={cn("size-2 rounded-full bg-primary", className)}
    />
  )
}
