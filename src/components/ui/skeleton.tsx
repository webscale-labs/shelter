"use client"

import * as React from "react"
import { SkeletonBox as SkulletBox } from "skullet/react"

import { cn } from "@/lib/utils"

/*
 * The theme sets Skullet's colours and radius through `--skullet-*` (dogwoman.css). Skullet
 * remembers each skeleton's last shape in localStorage, so call `forgetShapes` on sign-out.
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
