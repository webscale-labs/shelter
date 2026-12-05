"use client"

import * as React from "react"
import type { BaseUIEvent } from "@base-ui/react/types"

import { cn, durationMs } from "@/lib/utils"

/*
 * Attributes that menu and list primitives toggle on their active item.
 * Base UI menus and selects set `data-highlighted`; cmdk sets `data-selected`.
 */
const OBSERVED_ATTRIBUTES = ["data-highlighted", "data-selected", "aria-selected", "data-disabled", "data-picked"]

/**
 * A hover box that glides between items instead of each item painting its own hover.
 *
 * Render it as a child of the item container. The container must be `relative isolate`
 * so the box can sit behind the items.
 *
 * - `activeSelector` follows an item the primitive marks, such as `[data-highlighted]`
 *   in Base UI menus or `[data-selected=true]` in cmdk. Keyboard moves follow too.
 *   An item marked `data-picked` holds the box until the mark goes, so a picked menu row
 *   can blink in place while the pointer moves on.
 * - Without it, the box follows the pointer over `itemSelector` and keyboard focus.
 */
function Highlight({
  itemSelector,
  activeSelector,
  className,
}: {
  itemSelector: string
  activeSelector?: string
  className?: string
}) {
  const boxRef = React.useRef<HTMLDivElement>(null)

  React.useLayoutEffect(() => {
    const box = boxRef.current
    const container = box?.parentElement
    if (!box || !container) return

    let active: HTMLElement | null = null
    let visible = false
    let frame = 0
    let hideTimer = 0

    // A hidden box appears in place; a visible one travels to the next item. `snap` is for reflows.
    const place = (snap = false) => {
      if (!active || !active.isConnected || active.closest("[inert]")) {
        visible = false
        box.style.opacity = "0"
        return
      }

      const from = container.getBoundingClientRect()
      const to = active.getBoundingClientRect()
      // Popup entry scales affect viewport bounds, so convert back to local coordinates.
      const scaleX = container.offsetWidth ? from.width / container.offsetWidth : 1
      const scaleY = container.offsetHeight ? from.height / container.offsetHeight : 1
      if (!scaleX || !scaleY) return
      const x = (to.left - from.left) / scaleX + container.scrollLeft - container.clientLeft
      const y = (to.top - from.top) / scaleY + container.scrollTop - container.clientTop

      const instant = snap || !visible
      box.dataset.instant = String(instant)
      box.style.transform = `translate(${x}px, ${y}px)`
      box.style.width = `${to.width / scaleX}px`
      box.style.height = `${to.height / scaleY}px`
      box.style.opacity = "1"
      visible = true

      if (!instant) return

      // Commit the jump before transitions come back on.
      box.getBoundingClientRect()
      cancelAnimationFrame(frame)
      frame = requestAnimationFrame(() => {
        box.dataset.instant = "false"
      })
    }

    /*
     * Moving between items often clears the old item a moment before marking the new one.
     * Hiding waits briefly so that hand-off reads as one glide instead of a fade and a jump.
     */
    const setActive = (next: HTMLElement | null) => {
      window.clearTimeout(hideTimer)
      if (!next) {
        hideTimer = window.setTimeout(() => {
          active = null
          place()
        }, 80)
        return
      }
      if (next === active) return
      active = next
      place()
    }

    const cleanups: Array<() => void> = []

    // Lists that drop pointer events while scrolling fire a leave although the pointer never left.
    const stillInside = (event: PointerEvent) => {
      const rect = container.getBoundingClientRect()
      return (
        event.clientX >= rect.left &&
        event.clientX < rect.right &&
        event.clientY >= rect.top &&
        event.clientY < rect.bottom
      )
    }

    if (activeSelector) {
      const current = () =>
        container.querySelector<HTMLElement>("[data-picked]") ?? container.querySelector<HTMLElement>(activeSelector)
      const sync = () => setActive(current())
      const observer = new MutationObserver(() => {
        const next = current()
        if (next === active) place()
        else setActive(next)
      })
      observer.observe(container, {
        subtree: true,
        childList: true,
        attributes: true,
        attributeFilter: OBSERVED_ATTRIBUTES,
      })
      sync()
      cleanups.push(() => observer.disconnect())
    } else {
      const itemFrom = (target: EventTarget | null) => {
        const item = target instanceof Element ? target.closest<HTMLElement>(itemSelector) : null
        return item && container.contains(item) ? item : null
      }
      // The container itself shows through gaps between items; keep the box where it is.
      const onPointerOver = (event: PointerEvent) => {
        if (event.target === container) return
        setActive(itemFrom(event.target))
      }
      const onPointerLeave = (event: PointerEvent) => {
        if (!stillInside(event)) setActive(null)
      }
      const onFocusIn = (event: FocusEvent) => {
        if (event.target instanceof Element && event.target.matches(":focus-visible")) {
          setActive(itemFrom(event.target))
        }
      }
      const onFocusOut = (event: FocusEvent) => {
        if (!container.contains(event.relatedTarget as Node | null)) setActive(null)
      }

      container.addEventListener("pointerover", onPointerOver)
      container.addEventListener("pointerleave", onPointerLeave)
      container.addEventListener("focusin", onFocusIn)
      container.addEventListener("focusout", onFocusOut)
      cleanups.push(() => {
        container.removeEventListener("pointerover", onPointerOver)
        container.removeEventListener("pointerleave", onPointerLeave)
        container.removeEventListener("focusin", onFocusIn)
        container.removeEventListener("focusout", onFocusOut)
      })
    }

    // Items move when the container reflows, such as a command list filtering.
    const resize = new ResizeObserver(() => {
      if (!active) return
      place(true)
    })
    resize.observe(container)
    cleanups.push(() => resize.disconnect())

    // An item that turns inert, such as a list row on its way out, loses the box in a short fade.
    const inert = new MutationObserver(() => {
      if (!active?.closest("[inert]")) return
      box.dataset.instant = "true"
      place()
    })
    inert.observe(container, { subtree: true, attributes: true, attributeFilter: ["inert"] })
    cleanups.push(() => inert.disconnect())

    /*
     * Scrolling slides a new item under a resting pointer without any pointer event.
     * Re-hit-test after each scroll. Menus and cmdk get synthetic moves so their own highlight
     * (and Enter) follows; pointer-mode lists move the box directly.
     * Inside a shadow root, hit-testing and scroll events stay in that root.
     */
    const root = container.getRootNode() as Document | ShadowRoot
    let pointer: { x: number; y: number } | null = null
    let scrollFrame = 0
    const onPointerMove = (event: PointerEvent) => {
      if (event.isTrusted) pointer = { x: event.clientX, y: event.clientY }
    }
    const onContainerLeave = (event: PointerEvent) => {
      if (!stillInside(event)) pointer = null
    }
    const onScroll = () => {
      if (!pointer) return
      cancelAnimationFrame(scrollFrame)
      scrollFrame = requestAnimationFrame(() => {
        if (!pointer) return
        const { x, y } = pointer

        if (!activeSelector) {
          // Rows can drop pointer events mid-scroll, so find the row by its box instead of a hit-test.
          // Virtualized lists can reposition rows a frame after the scroll, so check twice. The box
          // travels to the new row like a pointer move would.
          const followPointer = () => {
            const item = Array.from(container.querySelectorAll<HTMLElement>(itemSelector)).find((row) => {
              const rect = row.getBoundingClientRect()
              return x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
            })
            if (!item) return
            window.clearTimeout(hideTimer)
            active = item
            place()
          }
          followPointer()
          scrollFrame = requestAnimationFrame(followPointer)
          return
        }

        const hit = root.elementFromPoint(x, y)
        if (!hit || !container.contains(hit)) return
        const item = hit.closest<HTMLElement>(itemSelector)
        if (!item || item.matches(activeSelector)) return

        // cmdk listens for pointermove; Base UI listens for mousemove and skips zero-movement events.
        const init = { bubbles: true, cancelable: true, clientX: x, clientY: y, movementX: 1 }
        item.dispatchEvent(new PointerEvent("pointermove", { ...init, pointerType: "mouse", isPrimary: true }))
        item.dispatchEvent(new MouseEvent("mousemove", init))
      })
    }
    container.addEventListener("pointermove", onPointerMove, { passive: true })
    container.addEventListener("pointerleave", onContainerLeave)
    const scrollTargets = root === document ? [document] : [document, root]
    for (const target of scrollTargets) {
      target.addEventListener("scroll", onScroll, { capture: true, passive: true })
    }
    cleanups.push(() => {
      cancelAnimationFrame(scrollFrame)
      container.removeEventListener("pointermove", onPointerMove)
      container.removeEventListener("pointerleave", onContainerLeave)
      for (const target of scrollTargets) target.removeEventListener("scroll", onScroll, { capture: true })
    })

    return () => {
      cancelAnimationFrame(frame)
      window.clearTimeout(hideTimer)
      for (const cleanup of cleanups) cleanup()
    }
  }, [itemSelector, activeSelector])

  return (
    <div
      ref={boxRef}
      aria-hidden
      data-slot="highlight"
      data-instant="true"
      style={{ opacity: 0 }}
      className={cn(
        "pointer-events-none absolute top-0 left-0 -z-10 rounded-sm bg-secondary",
        "transition-[transform,width,height,opacity,var(--theme-color-properties)] duration-slow ease-out",
        "data-[instant=true]:transition-[opacity,var(--theme-color-properties)] data-[instant=true]:duration-fast",
        className
      )}
    />
  )
}

/*
 * A pick that closes its list blinks the row first, as macOS menus do: the box goes off and back
 * on, then the list closes and the pick goes through. The blink confirms which row the click or
 * Enter landed on before the pick changes anything else on screen.
 *
 * Wrap a Base UI item's `onClick` with it, inside a container that renders a Highlight. The first
 * click is held back from Base UI and the item's own handlers. When the blink ends, a copy of that
 * click is dispatched and goes through as usual, so `onClick`, link navigation, value changes and
 * the close all come after the blink. Pass `closes` when only some picks close the list; the rest
 * don't blink. The blink runs through the Web Animations API, which reduced motion leaves alone:
 * it is a flash in place, not movement.
 */
const blinkKeyframes: Keyframe[] = [
  { opacity: 1, easing: "step-end" },
  { opacity: 0, easing: "step-end", offset: 1 / 3 },
  { opacity: 1, offset: 2 / 3 },
  { opacity: 1 },
]

const replayingPicks = new WeakSet<Element>()

function blinkOnPick<T extends HTMLElement>(
  onClick: ((event: BaseUIEvent<React.MouseEvent<T>>) => void) | undefined,
  closes?: (item: T) => boolean
) {
  return (event: BaseUIEvent<React.MouseEvent<T>>) => {
    const item = event.currentTarget
    const container = item.closest(":has(> [data-slot=highlight])")
    const box = container?.querySelector<HTMLElement>(":scope > [data-slot=highlight]")
    if (replayingPicks.has(item) || !container || !box || (closes && !closes(item))) {
      onClick?.(event)
      return
    }

    event.preventBaseUIHandler()
    event.preventDefault()
    // One pick per list: clicks and Enter presses during the blink do nothing.
    if (container.querySelector("[data-picked]")) return

    /*
     * The copy keeps the click's pointer type and count: Base UI reads them to tell a keyboard
     * or press-drag-release pick from a plain click.
     */
    const { detail, button, shiftKey, ctrlKey, altKey, metaKey } = event.nativeEvent
    const pointerType = event.nativeEvent instanceof PointerEvent ? event.nativeEvent.pointerType : ""
    item.dataset.picked = ""
    const replay = () => {
      delete item.dataset.picked
      if (!item.isConnected) return
      const click = new PointerEvent("click", {
        bubbles: true,
        cancelable: true,
        composed: true,
        detail,
        button,
        pointerType,
        shiftKey,
        ctrlKey,
        altKey,
        metaKey,
      })
      replayingPicks.add(item)
      try {
        item.dispatchEvent(click)
      } finally {
        replayingPicks.delete(item)
      }
    }
    box.animate(blinkKeyframes, { duration: durationMs("blink") }).finished.then(replay, replay)
  }
}

export { blinkOnPick, Highlight }
