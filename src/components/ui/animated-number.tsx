"use client"

import * as React from "react"
import { AnimatePresence, motion } from "motion/react"

import { usePrefersReducedMotion } from "@/lib/motion"
import { cn, duration } from "@/lib/utils"

type RollState = { dir: 1 | -1; still: boolean }

const roll = {
  enter: ({ dir, still }: RollState) => ({ y: still ? 0 : `${dir * 70}%`, opacity: 0 }),
  center: { y: 0, opacity: 1 },
  exit: ({ dir, still }: RollState) => ({ y: still ? 0 : `${dir * -70}%`, opacity: 0 }),
}

const rollEase = [0.23, 1, 0.32, 1] as const

const defaultFormat = (value: number) => value.toLocaleString()

const DIGITS = [..."0123456789"]

let measureContext: CanvasRenderingContext2D | null = null

/* The widest digit in the element's font, in em, so the slot scales with font size. */
function widestDigit(element: HTMLElement) {
  const style = getComputedStyle(element)
  const context = (measureContext ??= document.createElement("canvas").getContext("2d"))
  if (!context) return undefined
  const size = parseFloat(style.fontSize)
  context.font = `${style.fontStyle} ${style.fontWeight} ${style.fontSize} ${style.fontFamily}`
  return Math.max(...DIGITS.map((digit) => context.measureText(digit).width)) / size
}

/**
 * A number whose changed digits roll. Digits roll up when the value grows and down when it
 * shrinks. Columns are keyed by place from the right, so a carry only rolls the digits it changes.
 * Digit columns are as wide as the font's widest digit, so the width holds steady even in fonts
 * without tabular figures and only changes with the digit count. Under reduced motion digits
 * crossfade in place. With `still`, digits swap instantly and keep their steady slots, for values
 * that follow the pointer, such as chart tooltips, where a roll would trail behind.
 */
function AnimatedNumber({
  value,
  format = defaultFormat,
  still = false,
  className,
  ...props
}: Omit<React.ComponentProps<"span">, "children"> & {
  value: number
  format?: (value: number) => string
  /** Swap digits instantly instead of rolling them. */
  still?: boolean
}) {
  const reduceMotion = usePrefersReducedMotion()
  const digitsRef = React.useRef<HTMLSpanElement>(null)
  const [digitWidth, setDigitWidth] = React.useState<number>()
  const [previous, setPrevious] = React.useState(value)
  const [dir, setDir] = React.useState<1 | -1>(1)
  if (value !== previous) {
    setPrevious(value)
    setDir(value > previous ? 1 : -1)
  }

  // Measure before paint, and again once web fonts finish loading.
  React.useLayoutEffect(() => {
    const element = digitsRef.current
    if (!element) return
    const measure = () => setDigitWidth(widestDigit(element))
    measure()
    document.fonts.addEventListener("loadingdone", measure)
    return () => document.fonts.removeEventListener("loadingdone", measure)
  }, [])

  const text = format(value)
  const chars = [...text]
  const rollState: RollState = { dir, still: reduceMotion }
  const rollTransition = { duration: duration("slow"), ease: rollEase }

  return (
    <span data-slot="animated-number" className={cn("inline-flex tabular-nums", className)} {...props}>
      <span className="sr-only">{text}</span>
      {/* Each character is its own flex item, so the row keeps left-to-right order in any text direction. */}
      <span ref={digitsRef} aria-hidden dir="ltr" className="inline-flex overflow-hidden">
        {chars.map((char, index) => (
          <span
            key={chars.length - index}
            className="relative inline-flex justify-center"
            style={char >= "0" && char <= "9" && digitWidth ? { minWidth: `${digitWidth}em` } : undefined}
          >
            {still ? (
              <span className="inline-block whitespace-pre">{char}</span>
            ) : (
              <AnimatePresence mode="popLayout" initial={false} custom={rollState}>
                <motion.span
                  key={char}
                  custom={rollState}
                  variants={roll}
                  initial="enter"
                  animate="center"
                  exit="exit"
                  transition={rollTransition}
                  className="inline-block whitespace-pre"
                >
                  {char}
                </motion.span>
              </AnimatePresence>
            )}
          </span>
        ))}
      </span>
    </span>
  )
}

export { AnimatedNumber }
