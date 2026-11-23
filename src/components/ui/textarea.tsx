"use client"

import * as React from "react"

import { textHeight, textStyleOf, useFontsVersion, type TextStyle } from "@/lib/text-layout"
import { cn, durationMs } from "@/lib/utils"

const EASE_OUT = "cubic-bezier(0.23, 1, 0.32, 1)"
const PRE_WRAP = { whiteSpace: "pre-wrap" } as const

/* Safari before 26 and Firefox lack `field-sizing`, so the height is written from the prediction. */
const FIELD_SIZING = typeof CSS !== "undefined" && CSS.supports("field-sizing", "content")

/*
 * `field-sizing: content` snaps the height to the text, and CSS can't transition that change.
 * Each edit glides from the current height to the height after it. The overflow clips during
 * the glide, so the caret line slides into view instead of scrolling the text up. Edits that
 * reach a max height snap, because the text then needs to scroll.
 *
 * pretext predicts the next height from the new value, so the glide starts in the keystroke's
 * frame without a layout read. A ResizeObserver keeps the settled height and the box metrics
 * the prediction needs. When a glide ends it reads the real height and glides on to it if the
 * prediction missed. Where the prediction doesn't match the box, an edit reads the height after
 * it instead.
 *
 * Without `field-sizing` the glide writes the predicted height inline, and the real height is the
 * scroll height at the smallest box. At rest, after a width or font change, the box takes the
 * real height rather than the prediction. A height set by hand, such as a resize drag, stops the
 * growing in both modes.
 */
type HeightGlide = {
  /* Runs after React commits a new `value`. Typed edits have already glided. */
  valueChanged: () => void
  /* Runs when web fonts load, which changes the text's widths. */
  fontsChanged: () => void
  destroy: () => void
}

type Box = {
  style: TextStyle
  /* The width the text wraps at: the content box without a scrollbar. */
  wrapWidth: number
  /* Vertical padding and border. */
  inset: number
  borderY: number
  borderBox: boolean
  minHeight: number
  maxHeight: number
  /* Who sizes the field: CSS, this script, or nobody when a consumer opts out of `field-sizing`. */
  sizing: "css" | "script" | "none"
}

type Fit = { height: number; overflows: boolean }

function readBox(textarea: HTMLTextAreaElement, borderBoxWidth: number): Box {
  const css = getComputedStyle(textarea)
  const px = (value: string) => parseFloat(value) || 0
  const insetX = px(css.paddingLeft) + px(css.paddingRight) + px(css.borderLeftWidth) + px(css.borderRightWidth)
  const borderY = px(css.borderTopWidth) + px(css.borderBottomWidth)
  return {
    style: textStyleOf(textarea),
    wrapWidth: borderBoxWidth - insetX,
    inset: px(css.paddingTop) + px(css.paddingBottom) + borderY,
    borderY,
    borderBox: css.boxSizing === "border-box",
    minHeight: px(css.minHeight),
    maxHeight: css.maxHeight === "none" ? Infinity : px(css.maxHeight),
    sizing: !FIELD_SIZING ? "script" : css.getPropertyValue("field-sizing") === "content" ? "css" : "none",
  }
}

function glideHeight(textarea: HTMLTextAreaElement): HeightGlide {
  let box: Box | null = null
  let borderBoxWidth = 0
  let value = textarea.value

  // The `height` the box settles at, which a running glide heads to.
  let height: number | null = null
  let trusted = false
  let glide: { animation: Animation; from: number; to: number } | null = null

  // The inline height this glide wrote, so a height set by hand can be told apart. Browsers
  // reserialize fractional pixels, so the check compares numbers, not strings.
  let written: number | null = null
  const resizedByHand = () => {
    const inline = textarea.style.height
    return inline !== "" && (written === null || Math.abs(parseFloat(inline) - written) > 0.5)
  }
  const write = (next: number) => {
    written = next
    textarea.style.height = `${next}px`
  }

  const fit = (natural: number): Fit => ({
    height: Math.max(box!.minHeight, Math.min(natural, box!.maxHeight)),
    overflows: natural > box!.maxHeight,
  })

  // The `height` the text needs within min and max, and whether it overflows max and scrolls.
  const predict = (text: string) => {
    if (!box || box.sizing === "none" || resizedByHand()) return null
    const shown = text || textarea.placeholder

    // A textarea shows one more line than pretext when its text is empty or ends with a newline.
    const extraLine = shown === "" || shown.endsWith("\n") ? box.style.lineHeight : 0
    return fit(textHeight(shown, box.style, box.wrapWidth, PRE_WRAP) + extraLine + (box.borderBox ? box.inset : 0))
  }

  // Without `field-sizing`, the text's height is the scroll height at the smallest box.
  const measure = () => {
    if (!box) return null
    const inline = textarea.style.height
    textarea.style.height = "0px"
    const scroll = textarea.scrollHeight
    textarea.style.height = inline
    return fit(box.borderBox ? scroll + box.borderY : scroll - (box.inset - box.borderY))
  }

  const settleAt = (real: number) => {
    height = real
    const predicted = predict(textarea.value)
    trusted = predicted !== null && Math.abs(predicted.height - real) < 0.5
  }

  const stop = () => {
    glide?.animation.cancel()
    glide = null
  }

  const run = (start: number, end: number) => {
    stop()
    if (Math.abs(end - start) < 0.5 || window.matchMedia("(prefers-reduced-motion: reduce)").matches) return
    const animation = textarea.animate(
      { height: [`${start}px`, `${end}px`], overflow: ["clip", "clip"] },
      { duration: durationMs("base"), easing: EASE_OUT, fill: "forwards" }
    )
    animation.onfinish = settle
    glide = { animation, from: start, to: end }
  }

  // The glide holds its end height until the real height is read, so nothing paints in between.
  const settle = () => {
    if (!glide) return
    const target = glide.to
    stop()
    const measured = box?.sizing === "script" ? measure() : null
    const real = measured ? measured.height : parseFloat(getComputedStyle(textarea).height)
    if (measured) write(real)
    settleAt(real)
    run(target, real)
  }

  const update = () => {
    if (textarea.value === value) return
    value = textarea.value
    if (height === null || !box) return
    const script = box.sizing === "script"
    if (script && resizedByHand()) return stop()

    const progress = glide?.animation.effect?.getComputedTiming().progress
    const start = glide && progress != null ? glide.from + (glide.to - glide.from) * progress : height
    let next = trusted ? predict(value) : null
    if (!next && script) {
      stop()
      next = measure()
    }
    if (next) {
      if (glide && Math.abs(glide.to - next.height) < 0.5) return
      height = next.height
      if (script) write(height)
      if (next.overflows) stop()
      else run(start, height)
      return
    }

    stop()
    height = parseFloat(getComputedStyle(textarea).height)
    if (textarea.scrollHeight <= textarea.clientHeight) run(start, height)
  }

  // Without `field-sizing`, a new width or font changes where the text wraps, so the box takes the real height.
  const rewrite = () => {
    if (box?.sizing !== "script" || resizedByHand()) return false
    const next = measure()
    if (!next) return false
    write(next.height)
    settleAt(next.height)
    return true
  }

  const observer = new ResizeObserver(([entry]) => {
    if (glide) return
    const size = entry.borderBoxSize[0]
    const widthChanged = size.inlineSize !== borderBoxWidth
    borderBoxWidth = size.inlineSize
    box = readBox(textarea, borderBoxWidth)
    if (widthChanged && rewrite()) return
    settleAt(size.blockSize - (box.borderBox ? 0 : box.inset))
  })
  observer.observe(textarea)

  textarea.addEventListener("input", update)
  return {
    valueChanged: update,
    fontsChanged() {
      if (!box || glide || height === null) return
      box = readBox(textarea, borderBoxWidth)
      if (!rewrite()) settleAt(height)
    },
    destroy() {
      observer.disconnect()
      textarea.removeEventListener("input", update)
      stop()

      // A remount, such as a hot reload, starts from the browser's own height.
      if (written !== null && !resizedByHand()) textarea.style.height = ""
    },
  }
}

function Textarea({ className, ref, value, ...props }: React.ComponentProps<"textarea">) {
  const textareaRef = React.useRef<HTMLTextAreaElement>(null)
  const glideRef = React.useRef<HeightGlide>(null)

  const setRef = React.useCallback(
    (node: HTMLTextAreaElement | null) => {
      textareaRef.current = node
      if (typeof ref === "function") ref(node)
      else if (ref) ref.current = node
    },
    [ref]
  )

  // A layout effect, so a browser without `field-sizing` gets its first height before paint.
  React.useLayoutEffect(() => {
    if (!textareaRef.current) return
    const glide = glideHeight(textareaRef.current)
    glideRef.current = glide
    return () => {
      glide.destroy()
      glideRef.current = null
    }
  }, [])

  React.useLayoutEffect(() => {
    glideRef.current?.valueChanged()
  }, [value])

  const fontsVersion = useFontsVersion()
  React.useEffect(() => {
    glideRef.current?.fontsChanged()
  }, [fontsVersion])

  return (
    <textarea
      ref={setRef}
      data-slot="textarea"
      value={value}
      className={cn(
        "peer flex field-sizing-content min-h-16 w-full min-w-0 rounded-sm border border-input bg-background px-2.5 py-2 font-sans text-label text-foreground",
        "placeholder:text-muted-foreground",
        "focus-ring outline-transparent focus-visible:outline-ring",
        "transition-[outline-width,outline-offset,var(--theme-color-properties)] duration-base ease-out",
        "aria-invalid:outline-destructive aria-invalid:animate-shake",
        "disabled:cursor-not-allowed disabled:bg-disabled disabled:text-disabled-foreground disabled:placeholder:text-disabled-foreground",
        className
      )}
      {...props}
    />
  )
}

export { Textarea }
