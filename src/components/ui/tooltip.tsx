"use client"

import * as React from "react"
import { Tooltip as TooltipPrimitive } from "@base-ui/react/tooltip"

import { lineStats, plainText, shrinkWrapWidth, textStyleOf, useFontsVersion } from "@/lib/text-layout"
import { cn, EASE_OUT, prefersReducedMotion } from "@/lib/utils"

const TRAVEL_DURATION = 200
const TRIGGER_SELECTOR = '[data-slot="tooltip-trigger"]'
const TEXT_SELECTOR = ':scope > [data-slot="tooltip-text"]'

/* Triggers closer than this form a group whose gaps count as hovering. */
const ZONE_REACH = 16

/*
 * Each trigger's hover zone reaches halfway across the gap to every neighbour, so the pointer
 * never leaves a trigger while crossing a group and the neighbour opens through skip-delay.
 * The zone is the trigger's ::before, sized by `--tooltip-zone`. Without the variable the
 * ::before has no size, so a lone trigger keeps its own box. Zones are measured whenever the
 * pointer enters a trigger, so they follow layout changes.
 */
function sizeHoverZones() {
  const triggers = Array.from(document.querySelectorAll<HTMLElement>(TRIGGER_SELECTOR), (element) => ({
    element,
    rect: element.getBoundingClientRect(),
    static: getComputedStyle(element).position === "static",
  })).filter(({ rect }) => rect.width > 0 && rect.height > 0)

  for (const { element, rect: own, static: isStatic } of triggers) {
    // Gap to the nearest trigger on each side, or 0 when none is within reach.
    const sides = { top: 0, right: 0, bottom: 0, left: 0 }
    const nearer = (side: keyof typeof sides, gap: number) => {
      if (gap > 0 && gap <= ZONE_REACH && (sides[side] === 0 || gap < sides[side])) sides[side] = gap
    }
    for (const { rect } of triggers) {
      if (rect === own) continue
      if (Math.min(own.bottom, rect.bottom) > Math.max(own.top, rect.top)) {
        nearer("right", rect.left - own.right)
        nearer("left", own.left - rect.right)
      }
      if (Math.min(own.right, rect.right) > Math.max(own.left, rect.left)) {
        nearer("bottom", rect.top - own.bottom)
        nearer("top", own.top - rect.bottom)
      }
    }

    const { top, right, bottom, left } = sides
    if (!top && !right && !bottom && !left) {
      element.style.removeProperty("--tooltip-zone")
      continue
    }
    element.style.setProperty("--tooltip-zone", `${-top / 2}px ${-right / 2}px ${-bottom / 2}px ${-left / 2}px`)
    if (isStatic) element.style.position = "relative"
  }
}

/* The provider remembers the last tooltip that opened so the next one can travel from it. */
const TooltipGroupContext = React.createContext<React.RefObject<HTMLElement | null> | null>(null)
const TooltipOpenContext = React.createContext(false)

function TooltipProvider({ children }: { children: React.ReactNode }) {
  const lastOpenRef = React.useRef<HTMLElement | null>(null)

  return (
    <TooltipGroupContext value={lastOpenRef}>
      <TooltipPrimitive.Provider delay={400} timeout={600}>{children}</TooltipPrimitive.Provider>
    </TooltipGroupContext>
  )
}

/*
 * Joins the app's TooltipProvider so skip-delay works across siblings.
 * Open state is mirrored here so the content knows when it opens, including a reopen mid-exit.
 *
 * Escape closes an open tooltip before anything else hears it. Base UI's own Escape listener
 * sits on the document, after an enclosing dialog's, and a hover-opened tooltip isn't that
 * dialog's child, so the dialog would close first and take the tooltip with it.
 */
function Tooltip({ children }: { children: React.ReactNode }) {
  const [open, setOpen] = React.useState(false)
  const actionsRef = React.useRef<TooltipPrimitive.Root.Actions | null>(null)

  React.useEffect(() => {
    if (!open) return
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.isComposing) return
      actionsRef.current?.close()
      event.stopPropagation()
    }
    window.addEventListener("keydown", closeOnEscape, true)
    return () => window.removeEventListener("keydown", closeOnEscape, true)
  }, [open])

  return (
    <TooltipOpenContext value={open}>
      <TooltipPrimitive.Root open={open} onOpenChange={setOpen} disableHoverablePopup actionsRef={actionsRef}>
        {children}
      </TooltipPrimitive.Root>
    </TooltipOpenContext>
  )
}

function TooltipTrigger({
  className,
  onPointerEnter,
  ...props
}: Omit<React.ComponentProps<typeof TooltipPrimitive.Trigger>, "className"> & {
  className?: string
}) {
  return (
    <TooltipPrimitive.Trigger
      data-slot="tooltip-trigger"
      className={cn("before:absolute before:inset-(--tooltip-zone)", className)}
      onPointerEnter={(event) => {
        onPointerEnter?.(event)
        if (event.pointerType !== "touch") sizeHoverZones()
      }}
      {...props}
    />
  )
}

/*
 * When a tooltip opens while the previous one in its group is still exiting (skip-delay hops
 * between neighbours), the new one starts where the old one was and slides into place. The old
 * one holds still until the new one is placed, then hides and finishes its exit at once.
 * A plain-text tooltip also morphs from the old box's size to its own during the slide.
 */
function useTooltipTravel(open: boolean) {
  const group = React.useContext(TooltipGroupContext)
  const nodeRef = React.useRef<HTMLDivElement | null>(null)
  const openRef = React.useRef(false)
  const startedRef = React.useRef<HTMLDivElement | null>(null)
  const frameRef = React.useRef(0)
  const handOffRef = React.useRef<(() => void) | null>(null)

  const stop = React.useCallback(() => {
    cancelAnimationFrame(frameRef.current)
    handOffRef.current?.()
  }, [])

  const travel = React.useCallback((node: HTMLDivElement, previous: HTMLElement) => {
    const from = previous.getBoundingClientRect()
    node.dataset.travel = "pending"

    // The old tooltip holds still until the new one takes over, so no frame is left empty.
    // Its paused exit keeps Base UI from unmounting it in the meantime.
    const held = previous.getAnimations()
    for (const animation of held) animation.pause()
    const handOff = () => {
      handOffRef.current = null
      const superseded = previous.hasAttribute("data-closed")
      if (superseded) previous.dataset.superseded = ""
      for (const animation of held) {
        if (animation.playState !== "paused") continue
        if (superseded) animation.finish()
        else animation.play()
      }
    }
    handOffRef.current = handOff

    // The Positioner keeps an inline `opacity: 0` until it has computed its first position.
    const positioner = node.parentElement
    const step = () => {
      if (startedRef.current !== node || !node.isConnected) return handOff()
      if (!positioner || positioner.style.opacity === "0") {
        frameRef.current = requestAnimationFrame(step)
        return
      }

      // The Positioner is never transformed, so it shows where the popup comes to rest.
      const to = positioner.getBoundingClientRect()
      const text = node.querySelector<HTMLElement>(TEXT_SELECTOR)
      const timing: KeyframeAnimationOptions = { duration: TRAVEL_DURATION, easing: EASE_OUT, fill: "forwards" }

      // A morphing popup moves its top inline-start corner while its size changes; others slide
      // centre to centre. In right-to-left text the popup and its text hug the right edge.
      const rtl = getComputedStyle(node).direction === "rtl"
      const x = !text
        ? from.left + from.width / 2 - (to.left + to.width / 2)
        : rtl
          ? from.right - to.right
          : from.left - to.left
      const y = text ? from.top - to.top : from.top + from.height / 2 - (to.top + to.height / 2)

      // Hold the start offset inline so no frame shows the tooltip at its destination first.
      node.style.translate = `${x}px ${y}px`
      node.dataset.travel = "moving"
      handOff()

      if (!text) {
        const animation = node.animate({ translate: [`${x}px ${y}px`, "0px 0px"] }, timing)
        const settle = () => {
          node.style.translate = ""
          animation.cancel()
        }
        animation.finished.then(settle, settle)
        return
      }

      // The Positioner keeps its final size so it stays put while the popup resizes. The text
      // keeps its final width so it never rewraps, and is clipped to the growing box instead.
      positioner.style.width = `${to.width}px`
      positioner.style.height = `${to.height}px`
      text.style.width = `${text.getBoundingClientRect().width}px`
      const clipX = `${to.width - from.width}px`
      const clipY = `${to.height - from.height}px`
      const animations = [
        node.animate(
          {
            translate: [`${x}px ${y}px`, "0px 0px"],
            width: [`${from.width}px`, `${to.width}px`],
            height: [`${from.height}px`, `${to.height}px`],
          },
          timing
        ),
        text.animate({ clipPath: [rtl ? `inset(0 0 ${clipY} ${clipX})` : `inset(0 ${clipX} ${clipY} 0)`, "inset(0)"] }, timing),
      ]

      const settle = () => {
        node.style.translate = ""
        positioner.style.removeProperty("width")
        positioner.style.removeProperty("height")
        text.style.removeProperty("width")
        for (const animation of animations) animation.cancel()
      }
      animations[0].finished.then(settle, settle)
    }
    step()
  }, [])

  const start = React.useCallback(
    (node: HTMLDivElement) => {
      if (startedRef.current === node) return
      stop()
      startedRef.current = node
      delete node.dataset.superseded
      delete node.dataset.travel

      const previous = group?.current
      if (group) group.current = node
      if (!previous || previous === node || !previous.isConnected) return
      if (prefersReducedMotion()) return

      // The sibling closes in this commit or in a layout effect right after it; both have
      // landed by the microtask, which still runs before paint.
      queueMicrotask(() => {
        if (startedRef.current !== node || !previous.isConnected || !previous.hasAttribute("data-closed")) return
        travel(node, previous)
      })
    },
    [group, stop, travel]
  )

  React.useLayoutEffect(() => {
    openRef.current = open
    if (!open) {
      startedRef.current = null
      stop()
      return
    }
    if (nodeRef.current) start(nodeRef.current)
  }, [open, start, stop])

  React.useEffect(() => stop, [stop])

  return React.useCallback(
    (node: HTMLDivElement | null) => {
      nodeRef.current = node
      if (node && openRef.current) start(node)
    },
    [start]
  )
}

/*
 * A wrapped tooltip otherwise stays at its max width even when its lines end short. Plain text
 * gets the narrowest width that keeps its line count, which is also where `text-wrap: balance`
 * puts its breaks, so the box hugs balanced lines. Text that fits on one line keeps `w-fit`.
 */
function useShrinkWrap(text: string | null) {
  const fontsVersion = useFontsVersion()
  const nodeRef = React.useRef<HTMLDivElement | null>(null)
  const fitRef = React.useRef<(node: HTMLDivElement) => void>(() => {})

  React.useLayoutEffect(() => {
    const fit = (node: HTMLDivElement) => {
      node.style.removeProperty("width")
      if (!text) return
      const computed = getComputedStyle(node)
      const maxWidth = parseFloat(computed.maxWidth)
      const inset =
        computed.boxSizing === "border-box"
          ? parseFloat(computed.paddingLeft) +
            parseFloat(computed.paddingRight) +
            parseFloat(computed.borderLeftWidth) +
            parseFloat(computed.borderRightWidth)
          : 0
      if (!(maxWidth > inset)) return

      const style = textStyleOf(node)
      const available = maxWidth - inset
      const { lineCount } = lineStats(text, style, available)
      if (lineCount < 2) return

      // Smallest width that still fits the text in the same number of lines.
      let low = 0
      let high = available
      while (high - low > 0.25) {
        const mid = (low + high) / 2
        if (lineStats(text, style, mid).lineCount > lineCount) low = mid
        else high = mid
      }
      node.style.width = `${shrinkWrapWidth(text, style, high) + inset}px`
    }
    fitRef.current = fit
    if (nodeRef.current) fit(nodeRef.current)
  }, [text, fontsVersion])

  return React.useCallback((node: HTMLDivElement | null) => {
    nodeRef.current = node
    if (node) fitRef.current(node)
  }, [])
}

function TooltipContent({ children }: { children: React.ReactNode }) {
  const open = React.useContext(TooltipOpenContext)
  const travelRef = useTooltipTravel(open)
  const text = plainText(children)
  const fitRef = useShrinkWrap(text)

  // Fit before travel so the slide measures the popup at its final width.
  const popupRef = React.useCallback(
    (node: HTMLDivElement | null) => {
      fitRef(node)
      travelRef(node)
    },
    [fitRef, travelRef]
  )

  return (
    <TooltipPrimitive.Portal>
      <TooltipPrimitive.Positioner
        data-slot="tooltip-positioner"
        className="z-50 data-anchor-hidden:pointer-events-none data-anchor-hidden:opacity-0"
        sideOffset={4}
      >
        <TooltipPrimitive.Popup
          ref={popupRef}
          data-slot="tooltip-content"
          className={cn(
            // The available width is unset until the first placement, so the first fit uses the full cap.
            "w-fit max-w-[min(var(--container-xs),var(--available-width,var(--container-xs)))] rounded-sm bg-primary px-2 py-1 text-caption text-balance text-primary-foreground shadow-floating",
            "origin-(--transform-origin)",
            "transition-[opacity,scale,translate,var(--theme-color-properties)] duration-base ease-out data-ending-style:duration-fast",
            "not-data-travel:data-starting-style:scale-[0.97] not-data-travel:data-starting-style:opacity-0",
            "not-data-travel:data-starting-style:data-[side=bottom]:-translate-y-1 not-data-travel:data-starting-style:data-[side=left]:translate-x-1 not-data-travel:data-starting-style:data-[side=right]:-translate-x-1 not-data-travel:data-starting-style:data-[side=top]:translate-y-1",
            "not-data-travel:data-starting-style:data-[side=inline-start]:translate-x-1 not-data-travel:data-starting-style:data-[side=inline-end]:-translate-x-1",
            "rtl:not-data-travel:data-starting-style:data-[side=inline-start]:-translate-x-1 rtl:not-data-travel:data-starting-style:data-[side=inline-end]:translate-x-1",
            "data-ending-style:opacity-0",
            // Travel owns translate while open; opacity fades on exit.
            "data-travel:transition-[opacity,var(--theme-color-properties)] data-travel:data-open:transition-(--theme-color-properties) data-[travel=pending]:opacity-0",
            "data-superseded:data-closed:invisible"
          )}
        >
          {text === null ? children : <span data-slot="tooltip-text" className="block">{children}</span>}
        </TooltipPrimitive.Popup>
      </TooltipPrimitive.Positioner>
    </TooltipPrimitive.Portal>
  )
}

export { Tooltip, TooltipTrigger, TooltipContent, TooltipProvider }
