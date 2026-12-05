"use client"

import * as React from "react"
import { SkeletonBox as SkulletBox } from "skullet/react"

import { cn } from "@/lib/utils"

/*
 * Skeletons come from Skullet: `Skeleton` lays its content out unseen and draws a bar for each
 * line of text and a block for each image or control, so nothing moves when the content arrives.
 * Pass `data` with a `sample` to draw your own component from sample data, or `loading` to
 * measure the children as they are. `SkeletonSuspense` is a Suspense boundary with a measured
 * fallback, and `SkulletProvider` sets the reveal for everything inside.
 *
 * The theme sets the colours and radius through `--skullet-*` (dogwoman.css). Every bar on the
 * page shares one diagonal shimmer that moves at the same pace however wide a bar is, and holds
 * still under reduced motion. Skullet remembers each skeleton's last shape in localStorage, so
 * call `forgetShapes` on sign-out.
 */

/**
 * A hand-made shape for what doesn't measure well, such as a chart or a canvas, or for a
 * component's static `.Skeleton`. Size and round it with classes, or with `width`, `height` and
 * `radius`. It joins the page's shimmer like a measured bar.
 */
function SkeletonBox({ className, width, height, radius, style }: React.ComponentProps<typeof SkulletBox>) {
  return (
    <SkulletBox
      className={cn("h-[1em] w-3/5 rounded-(--skullet-radius)", className)}
      // Skullet writes its default size inline, so pass only what was asked for and let classes size the rest.
      style={{ width, height, borderRadius: radius, ...style }}
    />
  )
}

export { SkeletonBox }
export { Skeleton, SkeletonSuspense, SkulletProvider } from "skullet/react"
export { forgetShapes } from "skullet"
