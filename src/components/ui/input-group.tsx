"use client"

import type * as React from "react"

import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Textarea } from "@/components/ui/textarea"
import { cn } from "@/lib/utils"

type InputGroupProps = React.ComponentProps<"div">
type InputGroupAddonProps = React.ComponentProps<"div"> & {
  align?: "inline-start" | "inline-end" | "block-start" | "block-end"
}
type InputGroupButtonProps = React.ComponentProps<typeof Button>
type InputGroupTextProps = React.ComponentProps<"span">
type InputGroupInputProps = React.ComponentProps<typeof Input>
type InputGroupTextareaProps = React.ComponentProps<typeof Textarea>

function InputGroup({ className, ...props }: InputGroupProps) {
  return (
    <div
      role="group"
      data-slot="input-group"
      className={cn(
        "group/input-group relative flex min-h-8 w-full min-w-0 flex-wrap items-center rounded-sm border border-input bg-background",
        "focus-ring outline-transparent",
        "transition-[outline-width,outline-offset,var(--theme-color-properties)] duration-base ease-out",
        "has-[[data-slot=input-group-control]:focus-visible]:outline-2 has-[[data-slot=input-group-control]:focus-visible]:-outline-offset-2 has-[[data-slot=input-group-control]:focus-visible]:outline-ring",
        "has-[[data-slot=input-group-control][aria-invalid]:not([aria-invalid=false])]:outline-2 has-[[data-slot=input-group-control][aria-invalid]:not([aria-invalid=false])]:-outline-offset-2 has-[[data-slot=input-group-control][aria-invalid]:not([aria-invalid=false])]:outline-destructive",
        "aria-invalid:outline-destructive!",
        "has-[[data-slot=input-group-control]:disabled]:bg-disabled has-[[data-slot=input-group-control]:disabled]:text-disabled-foreground",
        className
      )}
      {...props}
    />
  )
}

const interactiveSelector =
  "button, a[href], input, textarea, select, summary, label, [tabindex], [contenteditable]:not([contenteditable=false]), [data-input-group-interactive], [role=button], [role=link], [role=checkbox], [role=radio], [role=switch], [role=combobox], [role=listbox], [role=menuitem], [role=menuitemcheckbox], [role=menuitemradio], [role=slider], [role=spinbutton], [role=textbox], [role=tab], [role=treeitem], [role=option]"

function InputGroupAddon({
  className,
  align = "inline-start",
  onClick,
  ...props
}: InputGroupAddonProps) {
  return (
    <div
      data-slot="input-group-addon"
      data-align={align}
      className={cn(
        "flex shrink-0 items-center gap-2 font-sans text-label text-muted-foreground",
        "[&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4",
        "group-has-[[data-slot=input-group-control]:disabled]/input-group:cursor-not-allowed group-has-[[data-slot=input-group-control]:disabled]/input-group:text-disabled-foreground",
        align === "inline-start" && "-order-10 self-stretch ps-2.5",
        align === "inline-end" && "order-10 self-stretch pe-2.5",
        align === "block-start" && "-order-20 w-full basis-full px-2.5 pt-2.5",
        align === "block-end" && "order-20 w-full basis-full px-2.5 pt-2 pb-2.5",
        className
      )}
      onClick={(event) => {
        onClick?.(event)
        if (event.defaultPrevented || !(event.target instanceof Element)) return
        const interactive = event.target.closest(interactiveSelector)
        if (interactive && event.currentTarget.contains(interactive)) return

        const group = event.currentTarget.closest('[data-slot="input-group"]')
        const control = group?.querySelector<HTMLInputElement | HTMLTextAreaElement>(
          '[data-slot="input-group-control"]:not(:disabled)'
        )
        control?.focus({ preventScroll: true })
      }}
      {...props}
    />
  )
}

function InputGroupButton({
  className,
  variant = "ghost",
  size = "sm",
  type = "button",
  ...props
}: InputGroupButtonProps) {
  return (
    <Button
      type={type}
      variant={variant}
      size={size}
      data-slot="input-group-button"
      className={cn("gap-1.5", className)}
      {...props}
    />
  )
}

function InputGroupText({ className, ...props }: InputGroupTextProps) {
  return (
    <span
      data-slot="input-group-text"
      className={cn(
        "inline-flex items-center gap-1.5 font-sans text-label text-muted-foreground",
        "[&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4",
        className
      )}
      {...props}
    />
  )
}

const controlStyles =
  "order-0 min-w-0 flex-1 rounded-none border-0 bg-transparent shadow-none outline-none! aria-invalid:animate-none disabled:bg-transparent"

function InputGroupInput({ className, ...props }: InputGroupInputProps) {
  return (
    <Input
      className={cn(controlStyles, "h-7.5", className)}
      {...props}
      data-slot="input-group-control"
    />
  )
}

function InputGroupTextarea({ className, ...props }: InputGroupTextareaProps) {
  return (
    <Textarea
      className={cn(controlStyles, "w-full resize-y", className)}
      {...props}
      data-slot="input-group-control"
    />
  )
}

export {
  InputGroup,
  InputGroupAddon,
  InputGroupButton,
  InputGroupText,
  InputGroupInput,
  InputGroupTextarea,
  type InputGroupProps,
  type InputGroupAddonProps,
  type InputGroupButtonProps,
  type InputGroupTextProps,
  type InputGroupInputProps,
  type InputGroupTextareaProps,
}
