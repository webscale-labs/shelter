"use client"

import { Switch as SwitchPrimitive } from "@base-ui/react/switch"

import { cn } from "@/lib/utils"

function Switch({
  className,
  ...props
}: Omit<SwitchPrimitive.Root.Props, "className"> & { className?: string }) {
  return (
    <SwitchPrimitive.Root
      data-slot="switch"
      className={cn(
        "peer group/switch inline-flex h-[18px] w-8 shrink-0 items-center rounded-full p-0.5",
        "bg-secondary-hover data-checked:bg-primary",
        "focus-ring outline-transparent focus-visible:outline-ring data-checked:focus-visible:outline-ring-primary",
        "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
        "aria-invalid:outline-destructive",
        "data-disabled:cursor-not-allowed data-disabled:bg-disabled data-disabled:data-checked:bg-disabled-foreground",
        // Forced colours paint backgrounds as Canvas, so the track gets a border and the thumb a system colour.
        "forced-colors:border forced-colors:border-[CanvasText] forced-colors:p-px",
        "forced-colors:data-checked:border-[Highlight] forced-colors:data-disabled:border-[GrayText]",
        className
      )}
      {...props}
    >
      {/* The thumb widens while pressed and stays anchored to its side. Checked sits at the inline end. */}
      <SwitchPrimitive.Thumb
        data-slot="switch-thumb"
        className={cn(
          "pointer-events-none block size-3.5 rounded-full bg-background",
          "translate-x-0 data-checked:translate-x-3.5 rtl:data-checked:-translate-x-3.5",
          "transition-[translate,width,var(--theme-color-properties)] duration-slow ease-out",
          "group-not-data-disabled/switch:group-active/switch:w-[18px] data-checked:group-not-data-disabled/switch:group-active/switch:translate-x-2.5",
          "rtl:data-checked:group-not-data-disabled/switch:group-active/switch:-translate-x-2.5",
          "group-data-disabled/switch:bg-secondary group-data-disabled/switch:data-checked:bg-disabled",
          "forced-colors:bg-[CanvasText] forced-colors:data-checked:bg-[Highlight]",
          "forced-colors:group-data-disabled/switch:bg-[GrayText] forced-colors:group-data-disabled/switch:data-checked:bg-[GrayText]"
        )}
      />
    </SwitchPrimitive.Root>
  )
}

export { Switch }
