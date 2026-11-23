"use client"

import * as React from "react"
import { Avatar as AvatarPrimitive } from "@base-ui/react/avatar"
import { useRender } from "@base-ui/react/use-render"

import { cn } from "@/lib/utils"

// Our parts merge classes with `cn`, so they take string classNames only.
type WithClassName<Props> = Omit<Props, "className"> & { className?: string }

function Avatar({
  className,
  size = "default",
  ...props
}: WithClassName<AvatarPrimitive.Root.Props> & {
  size?: "sm" | "default" | "lg"
}) {
  return (
    <AvatarPrimitive.Root
      data-slot="avatar"
      data-size={size}
      className={cn(
        "group/avatar relative flex size-8 shrink-0 overflow-hidden rounded-full select-none",
        "data-[size=sm]:size-6 data-[size=lg]:size-10",
        className
      )}
      {...props}
    />
  )
}

/* The image mounts once it has loaded, so its starting style is the load fade. */
function AvatarImage({ className, ...props }: WithClassName<AvatarPrimitive.Image.Props>) {
  return (
    <AvatarPrimitive.Image
      data-slot="avatar-image"
      className={cn(
        "aspect-square size-full rounded-full object-cover",
        "transition-[opacity,var(--theme-color-properties)] duration-slow ease-out data-starting-style:opacity-0",
        className
      )}
      {...props}
    />
  )
}

function AvatarFallback({ className, ...props }: WithClassName<AvatarPrimitive.Fallback.Props>) {
  return (
    <AvatarPrimitive.Fallback
      data-slot="avatar-fallback"
      className={cn(
        "flex size-full items-center justify-center rounded-full border border-accent bg-accent-subtle text-label font-bold text-foreground uppercase",
        "group-data-[size=sm]/avatar:text-caption group-data-[size=lg]/avatar:text-body",
        className
      )}
      {...props}
    />
  )
}

/**
 * Overlapping avatars. With `fan`, the group spreads them apart with a small gap while it is
 * hovered, holds keyboard focus, or has an open popup inside, such as a popover on the count.
 * The avatar under the pointer lifts above its neighbours.
 *
 * The spread uses transforms, so the group's layout box keeps its size and the fanned avatars
 * may cover content after them on the inline end. While fanned, a hit area behind them stretches over the
 * fanned width, so the gaps between avatars still count as hovering the group.
 */
function AvatarGroup({
  className,
  fan = false,
  ref,
  ...props
}: React.ComponentProps<"div"> & { fan?: boolean }) {
  const groupRef = React.useRef<HTMLDivElement>(null)
  const setRef = React.useCallback(
    (node: HTMLDivElement | null) => {
      groupRef.current = node
      if (typeof ref === "function") ref(node)
      else if (ref) ref.current = node
    },
    [ref]
  )

  /*
   * Each avatar moves by its index times the spread, so later avatars travel further.
   * Indexes come from the DOM, so wrappers such as a Popover around the count still work.
   * Out-of-flow children, such as the focus guards an open popover inserts, are skipped.
   */
  React.useLayoutEffect(() => {
    const group = groupRef.current
    if (!fan || !group) return

    const index = () => {
      const stacked = (Array.from(group.children) as HTMLElement[]).filter((child) => {
        const { position } = getComputedStyle(child)
        return position !== "fixed" && position !== "absolute"
      })
      stacked.forEach((child, i) => child.style.setProperty("--avatar-index", String(i)))
      group.style.setProperty("--avatar-count", String(stacked.length))
    }

    index()
    const observer = new MutationObserver(index)
    observer.observe(group, { childList: true })
    return () => observer.disconnect()
  }, [fan])

  return (
    <div
      ref={setRef}
      data-slot="avatar-group"
      data-fan={fan || undefined}
      className={cn(
        // Each avatar after the first tucks under its neighbour. Leading margins, unlike
        // `space-x`, stay right when a popover inserts hidden focus guards beside the count.
        "group/avatar-group flex *:not-first:-ms-1.5",
        "*:data-[slot=avatar]:ring-2 *:data-[slot=avatar]:ring-background",
        fan && [
          "relative isolate [--avatar-spread:10px]",
          "*:transition-[translate,scale,var(--theme-color-properties)] *:duration-base *:ease-out",
          "[&:is(:hover,:has(:focus-visible),:has([data-popup-open]))]:*:translate-x-[calc(var(--avatar-index)*var(--avatar-spread))]",
          "rtl:[&:is(:hover,:has(:focus-visible),:has([data-popup-open]))]:*:-translate-x-[calc(var(--avatar-index)*var(--avatar-spread))]",
          "*:hover:z-10 *:hover:scale-110",
          "after:absolute after:inset-y-0 after:start-0 after:-z-10 after:hidden",
          "after:w-[calc(100%+(var(--avatar-count)-1)*var(--avatar-spread))]",
          "[&:is(:hover,:has([data-popup-open]))]:after:block",
        ],
        className
      )}
      {...props}
    />
  )
}

/* Render it as a button, for example as a popover trigger, to list the people it counts. */
function AvatarGroupCount({ className, render, ...props }: useRender.ComponentProps<"div">) {
  return useRender({
    defaultTagName: "div",
    render,
    props: {
      "data-slot": "avatar-group-count",
      className: cn(
        "relative flex size-8 shrink-0 items-center justify-center rounded-full border bg-secondary text-caption font-bold text-secondary-foreground tabular-nums ring-2 ring-background",
        "group-has-data-[size=sm]/avatar-group:size-6",
        "group-has-data-[size=lg]/avatar-group:size-10 group-has-data-[size=lg]/avatar-group:text-label",
        "[button&]:cursor-default [button&]:hover:bg-secondary-hover [button&]:data-popup-open:bg-secondary-hover",
        "focus-ring outline-transparent focus-visible:outline-ring",
        // Lists translate and scale too, since this competes with a fanning group's transition.
        "transition-[var(--theme-color-properties),outline-width,outline-offset,translate,scale] duration-base ease-out",
        className
      ),
      ...props,
    },
  })
}

export { Avatar, AvatarImage, AvatarFallback, AvatarGroup, AvatarGroupCount }
