"use client"

import * as React from "react"
import { AnimatePresence, motion, useAnimate, usePresence, useReducedMotion } from "motion/react"

import { cn, duration, durationMs } from "@/lib/utils"

const ease = [0.23, 1, 0.32, 1] as const
const easeCss = `cubic-bezier(${ease.join(", ")})`
const ITEM = "[data-slot=animated-list-item]"

// Rows whose top hairline a leaving row above them is folding away.
const folding = new WeakMap<Element, Animation>()

/**
 * Animates keyed children as they enter, leave and reorder. Each child gets a wrapper that
 * fades up into place, and siblings glide to their new positions when the list changes.
 *
 * The first render staggers entrances by `stagger` seconds per item, capped at `maxStagger`
 * items. Later additions enter at once. A leaving item fades and shrinks slightly while its
 * height, hairline and gap collapse, so the items below glide up in the same motion. It renders
 * no container of its own, so place it inside a list element such as ItemGroup.
 * Under reduced motion items only fade, and the items below snap into place.
 */
function AnimatedList({
  children,
  as = "div",
  stagger = 0.025,
  maxStagger = 8,
  itemClassName,
}: {
  children: React.ReactNode
  /** Use `"li"` inside a `ul` or `ol`. */
  as?: "div" | "li"
  stagger?: number
  maxStagger?: number
  itemClassName?: string
}) {
  const reduceMotion = useReducedMotion() ?? false
  const [entered, setEntered] = React.useState(false)
  React.useEffect(() => setEntered(true), [])

  return (
    <AnimatePresence>
      {React.Children.toArray(children).map((child, index) => {
        if (!React.isValidElement(child)) return child

        return (
          <AnimatedListItem
            key={child.key}
            as={as}
            delay={entered ? 0 : Math.min(index, maxStagger - 1) * stagger}
            reduceMotion={reduceMotion}
            className={itemClassName}
          >
            {child}
          </AnimatedListItem>
        )
      })}
    </AnimatePresence>
  )
}

function AnimatedListItem({
  as,
  delay,
  reduceMotion,
  className,
  children,
}: {
  as: "div" | "li"
  delay: number
  reduceMotion: boolean
  className?: string
  children: React.ReactNode
}) {
  const [isPresent, safeToRemove] = usePresence()
  const [scope, animate] = useAnimate<HTMLDivElement & HTMLLIElement>()
  const MotionItem = as === "li" ? motion.li : motion.div
  const offset = reduceMotion ? 0 : 4
  const removeRef = React.useRef(safeToRemove)
  removeRef.current = safeToRemove

  React.useEffect(() => {
    if (isPresent) return
    const row = scope.current
    let state: "leaving" | "left" | "back" = "leaving"

    const fade = animate(
      row,
      reduceMotion ? { opacity: 0 } : { opacity: 0, scale: 0.98 },
      { duration: duration("fast"), ease }
    )
    const collapses: Animation[] = []
    let folded: Element | undefined

    /*
     * The row collapses its height and trailing gap, so removing it later moves nothing. A hairline
     * sits on top of every row that follows another row. Chrome rounds a border between 0 and 1px
     * up to 1px, so a hairline keeps its width and a negative margin takes up its space instead.
     * The width drops to zero in the last frame, when the margin lets go.
     */
    if (!reduceMotion && row.parentElement) {
      const timing: KeyframeAnimationOptions = { duration: durationMs("base"), easing: easeCss, fill: "forwards" }
      const style = getComputedStyle(row)
      const gap = parseFloat(getComputedStyle(row.parentElement).rowGap) || 0
      const from = { height: style.height, marginBottom: style.marginBottom }
      const to = { height: "0px", marginBottom: `${-gap}px` }

      // A row above may already be folding this row's hairline.
      const hairline = folding.has(row) ? 0 : parseFloat(style.borderTopWidth)
      collapses.push(
        row.animate(
          hairline
            ? [
                { ...from, borderTopWidth: `${hairline}px` },
                { ...to, offset: 1, borderTopWidth: `${hairline}px`, marginBottom: `${-gap - hairline}px` },
                { ...to, offset: 1, borderTopWidth: "0px" },
              ]
            : [from, to],
          timing
        )
      )

      /*
       * When no present row comes before this one, the next present row becomes first once this
       * one goes and loses its hairline. That hairline fades as it slides up into this row.
       */
      let leads = true
      for (let el = row.previousElementSibling; el?.matches(ITEM); el = el.previousElementSibling) {
        if (!el.hasAttribute("data-exiting")) {
          leads = false
          break
        }
      }
      let next = row.nextElementSibling
      while (next?.matches(`${ITEM}[data-exiting]`)) next = next.nextElementSibling
      const nextStyle = next?.matches(ITEM) && !folding.has(next) ? getComputedStyle(next) : undefined
      const nextHairline = nextStyle?.borderTopWidth ?? "0px"
      if (leads && next && nextStyle && nextHairline !== "0px") {
        const fold = next.animate(
          [
            { borderTopWidth: nextHairline, borderTopColor: nextStyle.borderTopColor, marginTop: "0px" },
            { offset: 1, borderTopWidth: nextHairline, borderTopColor: "transparent", marginTop: `-${nextHairline}` },
            { offset: 1, borderTopWidth: "0px", borderTopColor: "transparent", marginTop: "0px" },
          ],
          timing
        )
        folding.set(next, fold)
        folded = next
        collapses.push(fold)
      }
    }

    Promise.all([fade, ...collapses.map((collapse) => collapse.finished)]).then(
      () => {
        if (state !== "leaving") return
        state = "left"
        removeRef.current?.()
      },
      () => {}
    )

    // A row that comes back before it finishes leaving reverses into place.
    return () => {
      if (folded) folding.delete(folded)
      if (state === "left") {
        for (const collapse of collapses) collapse.cancel()
        return
      }
      state = "back"
      fade.stop()
      animate(row, { opacity: 1, scale: 1 }, { duration: duration("fast"), ease })
      for (const collapse of collapses) {
        collapse.onfinish = () => collapse.cancel()
        collapse.reverse()
      }
    }
    // The exit runs once per removal. Other inputs are read when it starts.
  }, [isPresent])

  return (
    <MotionItem
      ref={scope}
      data-slot="animated-list-item"
      data-exiting={isPresent ? undefined : ""}
      inert={!isPresent}
      layout={reduceMotion ? false : "position"}
      initial={{ opacity: 0, y: offset }}
      animate={{ opacity: 1, y: 0, transition: { duration: duration("slow"), ease, delay } }}
      transition={{ layout: { duration: duration("slow"), ease } }}
      style={{ originY: 0 }}
      className={cn("data-exiting:pointer-events-none data-exiting:overflow-hidden", className)}
    >
      {children}
    </MotionItem>
  )
}

export { AnimatedList }
