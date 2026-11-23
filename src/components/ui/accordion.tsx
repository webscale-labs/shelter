"use client"

import { Accordion as AccordionPrimitive } from "@base-ui/react/accordion"
import ArrowDown01Icon from "@hugeicons/core-free-icons/ArrowDown01Icon"
import { HugeiconsIcon } from "@hugeicons/react"

import { cn } from "@/lib/utils"

// Our parts merge classes with `cn`, so they take string classNames only.
type WithClassName<Props> = Omit<Props, "className"> & { className?: string }

/*
 * Base UI owns the value. It is an array of open item values in both modes, and `multiple`
 * lets more than one item stay open.
 */
function Accordion({ className, ...props }: WithClassName<AccordionPrimitive.Root.Props>) {
  return <AccordionPrimitive.Root data-slot="accordion" className={cn("flex w-full flex-col", className)} {...props} />
}

// The hairline sits on the item, so it rides on the panel heights above it.
function AccordionItem({ className, ...props }: WithClassName<AccordionPrimitive.Item.Props>) {
  return (
    <AccordionPrimitive.Item data-slot="accordion-item" className={cn("border-b last:border-b-0", className)} {...props} />
  )
}

function AccordionTrigger({ className, children, ...props }: WithClassName<AccordionPrimitive.Trigger.Props>) {
  return (
    <AccordionPrimitive.Header data-slot="accordion-header" className="flex">
      <AccordionPrimitive.Trigger
        data-slot="accordion-trigger"
        className={cn(
          "group/accordion-trigger flex flex-1 items-start justify-between gap-4 rounded-sm py-3 text-start font-sans text-label font-bold text-foreground",
          "focus-ring outline-transparent focus-visible:outline-ring",
          "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
          "data-disabled:pointer-events-none data-disabled:text-disabled-foreground",
          className
        )}
        {...props}
      >
        {children}

        {/* Turns with the panel and darkens while the row is hovered. */}
        <HugeiconsIcon
          data-slot="accordion-chevron"
          aria-hidden
          icon={ArrowDown01Icon}
          strokeWidth={2}
          className={cn(
            "mt-0.5 size-4 shrink-0 text-muted-foreground transition-[rotate,var(--theme-color-properties)] duration-slow ease-out",
            "group-hover/accordion-trigger:text-foreground group-data-panel-open/accordion-trigger:rotate-180",
            "group-data-disabled/accordion-trigger:text-disabled-foreground"
          )}
        />
      </AccordionPrimitive.Trigger>
    </AccordionPrimitive.Header>
  )
}

/*
 * Height follows Base UI's measured var. Opening and closing glide over the same duration and
 * curve, so when one item opens as another closes the two heights trade off and the rows
 * below barely move. The content fades in with the height and fades out sooner.
 *
 * `className` styles the inner box, because padding on the panel itself would keep it from
 * folding to zero.
 */
function AccordionContent({ className, children, ...props }: WithClassName<AccordionPrimitive.Panel.Props>) {
  return (
    <AccordionPrimitive.Panel
      data-slot="accordion-content"
      className={cn(
        "h-(--accordion-panel-height) overflow-hidden text-label text-muted-foreground",
        "[&[hidden]:not([hidden=until-found])]:hidden",
        "[transition:height_var(--duration-slow)_var(--ease-out),opacity_var(--duration-slow)_var(--ease-out)]",
        "data-starting-style:h-0 data-starting-style:opacity-0",
        "data-ending-style:h-0 data-ending-style:opacity-0 data-ending-style:[transition-duration:var(--duration-slow),var(--duration-base)]"
      )}
      {...props}
    >
      <div className={cn("pb-3", className)}>{children}</div>
    </AccordionPrimitive.Panel>
  )
}

export { Accordion, AccordionItem, AccordionTrigger, AccordionContent }
