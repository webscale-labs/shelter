"use client"

import * as React from "react"
import ViewIcon from "@hugeicons/core-free-icons/ViewIcon"
import ViewOffSlashIcon from "@hugeicons/core-free-icons/ViewOffSlashIcon"
import { HugeiconsIcon } from "@hugeicons/react"

import { cn, durationMs } from "@/lib/utils"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"

const swapIn = [
  "col-start-1 row-start-1 transition-[opacity,scale,filter,var(--theme-color-properties)] duration-base ease-out",
  "opacity-0 scale-80 blur-[2px] group-data-visible/password-toggle:opacity-100 group-data-visible/password-toggle:scale-100 group-data-visible/password-toggle:blur-[0px]",
]

const swapOut = [
  "col-start-1 row-start-1 transition-[opacity,scale,filter,var(--theme-color-properties)] duration-base ease-out",
  "blur-[0px] group-data-visible/password-toggle:opacity-0 group-data-visible/password-toggle:scale-80 group-data-visible/password-toggle:blur-[2px]",
]

const EASE_OUT = "cubic-bezier(0.23, 1, 0.32, 1)"

/*
 * The new characters or dots resolve out of a soft glow while the icon swaps. A text shadow
 * in the text color stands in for blur, so the field's border and padding stay sharp. Under
 * reduced motion the text only fades in.
 */
function resolveText(input: HTMLInputElement) {
  const color = getComputedStyle(input).color
  const reduceMotion = window.matchMedia("(prefers-reduced-motion: reduce)").matches
  input.animate(
    reduceMotion
      ? [{ color: "transparent" }, { color }]
      : [
          { color: "transparent", textShadow: `0 0 6px ${color}` },
          { color, textShadow: "0 0 0 transparent" },
        ],
    { duration: durationMs("slow"), easing: EASE_OUT }
  )
}

/**
 * A password field with a show and hide toggle at its right edge. Props pass through to
 * `Input`, and `className` styles the input itself. The wrapper shakes when the field turns
 * invalid, so the toggle moves with it.
 */
function PasswordInput({
  className,
  disabled,
  ref,
  ...props
}: Omit<React.ComponentProps<typeof Input>, "type">) {
  const [visible, setVisible] = React.useState(false)
  const inputRef = React.useRef<HTMLInputElement>(null)
  const selection = React.useRef<[number | null, number | null, "forward" | "backward" | "none" | null]>(null)
  const setRef = React.useCallback(
    (node: HTMLInputElement | null) => {
      inputRef.current = node
      if (typeof ref === "function") ref(node)
      else if (ref) ref.current = node
    },
    [ref]
  )

  /*
   * Chrome resets the selection when it rebuilds the field for a new `type`, and it rebuilds on
   * the next layout. Reading the size forces that layout, so the restored caret sticks.
   */
  React.useLayoutEffect(() => {
    const input = inputRef.current
    const saved = selection.current
    selection.current = null
    if (!input || !saved) return
    input.getBoundingClientRect()
    input.setSelectionRange(saved[0], saved[1], saved[2] ?? undefined)
    resolveText(input)
  }, [visible])

  function toggle() {
    const input = inputRef.current
    if (input) selection.current = [input.selectionStart, input.selectionEnd, input.selectionDirection]
    setVisible((value) => !value)
  }

  return (
    <div data-slot="password-input" className="relative w-full min-w-0 has-aria-invalid:animate-shake">
      <Input
        ref={setRef}
        type={visible ? "text" : "password"}
        disabled={disabled}
        className={cn("pe-9 aria-invalid:animate-none [&::-ms-reveal]:hidden", className)}
        {...props}
      />
      <Button
        type="button"
        data-slot="password-input-toggle"
        data-visible={visible || undefined}
        variant="ghost"
        size="icon-sm"
        disabled={disabled}
        aria-label={visible ? "Hide password" : "Show password"}
        aria-pressed={visible}
        className="group/password-toggle absolute end-1 top-1 size-6 text-muted-foreground hover:text-foreground"
        // Pressing the toggle leaves focus and the caret in the field.
        onMouseDown={(event) => event.preventDefault()}
        onClick={toggle}
      >
        <span aria-hidden className="grid">
          <HugeiconsIcon icon={ViewIcon} strokeWidth={2} className={cn(swapOut)} />
          <HugeiconsIcon icon={ViewOffSlashIcon} strokeWidth={2} className={cn(swapIn)} />
        </span>
      </Button>
    </div>
  )
}

export { PasswordInput }
