"use client"
import { Avatar as AvatarPrimitive } from "@base-ui/react/avatar"

import { part } from "@/components/ui/part"
import { cn, type WithClassName } from "@/lib/utils"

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
const AvatarImage = part(
  AvatarPrimitive.Image,
  "avatar-image",
  "aspect-square size-full rounded-full object-cover",
  "transition-[opacity,var(--theme-color-properties)] duration-slow ease-out data-starting-style:opacity-0"
)

const AvatarFallback = part(
  AvatarPrimitive.Fallback,
  "avatar-fallback",
  "flex size-full items-center justify-center rounded-full border border-accent bg-accent-subtle text-label font-bold text-foreground uppercase",
  "group-data-[size=sm]/avatar:text-caption group-data-[size=lg]/avatar:text-body"
)

export { Avatar, AvatarImage, AvatarFallback }
