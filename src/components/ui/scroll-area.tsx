"use client"

import { ScrollArea as ScrollAreaPrimitive } from "@base-ui/react/scroll-area"

import { cn } from "@/lib/utils"

type WithClassName<Props> = Omit<Props, "className"> & { className?: string }

/*
 * A scroller with slim overlay scrollbars. Both scrollbars are built in, and each mounts only
 * while its axis overflows. The viewport fades whichever edges hide content, and each fade grows
 * over the first 36px of scroll toward that edge, like `scroll-fade-y`. The focus ring sits on the
 * root, because the fade masks the viewport's own edges.
 */
function ScrollArea({
  className,
  viewportClassName,
  children,
  ...props
}: WithClassName<ScrollAreaPrimitive.Root.Props> & { viewportClassName?: string }) {
  return (
    <ScrollAreaPrimitive.Root
      data-slot="scroll-area"
      className={cn(
        "relative min-h-0",
        "focus-ring outline-transparent has-[[data-slot=scroll-area-viewport]:focus-visible]:outline-2 has-[[data-slot=scroll-area-viewport]:focus-visible]:-outline-offset-2 has-[[data-slot=scroll-area-viewport]:focus-visible]:outline-ring",
        "transition-[outline-width,outline-offset,var(--theme-color-properties)] duration-base ease-out",
        className
      )}
      {...props}
    >
      <ScrollAreaPrimitive.Viewport
        data-slot="scroll-area-viewport"
        className={cn("size-full overscroll-contain rounded-[inherit] outline-hidden scroll-area-fade", viewportClassName)}
      >
        {children}
      </ScrollAreaPrimitive.Viewport>
      <ScrollBar orientation="vertical" />
      <ScrollBar orientation="horizontal" />
      <ScrollAreaPrimitive.Corner data-slot="scroll-area-corner" />
    </ScrollAreaPrimitive.Root>
  )
}

/*
 * The bar fades in while the area scrolls or the pointer is over it, and fades out once both
 * stop. Base UI holds `data-scrolling` for 500ms after the last scroll, so that idle gap comes
 * before the slower fade out. The thumb is 4px and widens to 8px toward the content while the
 * pointer is on the bar or drags the thumb.
 */
function ScrollBar({ className, orientation = "vertical", ...props }: WithClassName<ScrollAreaPrimitive.Scrollbar.Props>) {
  return (
    <ScrollAreaPrimitive.Scrollbar
      data-slot="scroll-area-scrollbar"
      orientation={orientation}
      className={cn(
        "group/scrollbar z-10 flex p-0.5",
        "opacity-0 transition-opacity duration-slower ease-out",
        "data-hovering:opacity-100 data-scrolling:opacity-100 data-hovering:duration-base data-scrolling:duration-fast",
        "data-[orientation=vertical]:w-3 data-[orientation=vertical]:justify-end",
        "data-[orientation=horizontal]:h-3 data-[orientation=horizontal]:flex-col data-[orientation=horizontal]:justify-end",
        className
      )}
      {...props}
    >
      <ScrollAreaPrimitive.Thumb
        data-slot="scroll-area-thumb"
        className={cn(
          "shrink-0 rounded-full bg-muted-foreground/35",
          "transition-[width,height,var(--theme-color-properties)] duration-base ease-out",
          "group-hover/scrollbar:bg-muted-foreground/55 active:bg-muted-foreground/70",
          "data-[orientation=vertical]:w-1 data-[orientation=vertical]:group-hover/scrollbar:w-2 data-[orientation=vertical]:active:w-2",
          "data-[orientation=horizontal]:h-1 data-[orientation=horizontal]:group-hover/scrollbar:h-2 data-[orientation=horizontal]:active:h-2"
        )}
      />
    </ScrollAreaPrimitive.Scrollbar>
  )
}

export { ScrollArea, ScrollBar }
