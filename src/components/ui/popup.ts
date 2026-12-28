import { isSecondaryClick } from "@/lib/utils"

/** Grows a popup in from 4px toward its trigger. Closing fades it. */
export const POPUP_MOTION = [
  "transition-[opacity,scale,translate,var(--theme-color-properties)] duration-base ease-out",
  "data-starting-style:scale-[0.97] data-starting-style:opacity-0",
  "data-starting-style:data-[side=bottom]:-translate-y-1 data-starting-style:data-[side=top]:translate-y-1",
  "data-starting-style:data-[side=left]:translate-x-1 data-starting-style:data-[side=right]:-translate-x-1",
  "data-starting-style:data-[side=inline-start]:translate-x-1 data-starting-style:data-[side=inline-end]:-translate-x-1",
  "rtl:data-starting-style:data-[side=inline-start]:-translate-x-1 rtl:data-starting-style:data-[side=inline-end]:translate-x-1",
  "data-ending-style:opacity-0 data-ending-style:duration-fast",
]

/** The `onMouseDown` of a control that opens a popup on press. A secondary click only brings up the context menu. */
export function onTriggerMouseDown<
  Event extends { button: number; ctrlKey: boolean; preventBaseUIHandler: () => void },
>(onMouseDown: ((event: Event) => void) | undefined) {
  return (event: Event) => {
    if (isSecondaryClick(event)) event.preventBaseUIHandler()
    onMouseDown?.(event)
  }
}
