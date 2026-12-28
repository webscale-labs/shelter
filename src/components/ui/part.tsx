import * as React from "react"

import { cn, type WithClassName } from "@/lib/utils"

/** The component of a part of a control that is only an `Element` with a slot name, and with `classes` of its own if any. */
export function part<Element extends React.ElementType>(Element: Element, slot: string, ...classes: string[]) {
  const Tag: React.ElementType = Element
  function Part({ className, ...props }: WithClassName<React.ComponentProps<Element>>) {
    return <Tag data-slot={slot} className={cn(classes, className) || undefined} {...props} />
  }
  Part.displayName = slot
  return Part
}
