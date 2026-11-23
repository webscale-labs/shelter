"use client"

/*
 * `DirectionProvider` tells Base UI parts which way text reads, so arrow keys, sliders, tab
 * indicators and popup sides follow it. It sets no DOM attribute, so also put `dir` on `<html>`
 * or a wrapper for CSS. `useDirection` reads the nearest provider's direction.
 */
export { DirectionProvider, useDirection, type TextDirection } from "@base-ui/react/direction-provider"
