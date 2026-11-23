import * as React from "react"
import { cva, type VariantProps } from "class-variance-authority"

import { cn } from "@/lib/utils"

const alertVariants = cva(
  [
    "relative grid w-full grid-cols-[3px_minmax(0,1fr)] grid-rows-[1fr] gap-x-3 overflow-hidden rounded-md border bg-card p-3 text-start text-label text-card-foreground",
    "transition-[grid-template-rows,padding,border-width,margin,opacity,var(--theme-color-properties)] duration-slow ease-out",
    "starting:grid-rows-[0fr] starting:my-0 starting:border-y-0 starting:py-0 starting:opacity-0",
  ],
  {
    variants: {
      tone: {
        neutral: "[--alert-tone:var(--primary)]",
        accent: "[--alert-tone:var(--accent)]",
        success: "[--alert-tone:var(--success)]",
        warning: "[--alert-tone:var(--warning)]",
        danger: "[--alert-tone:var(--destructive)]",
      },
    },
    defaultVariants: {
      tone: "neutral",
    },
  }
)

/*
 * The body is a grid so an optional leading icon spans the title and
 * description rows, and an optional action sits in a trailing column.
 *
 * A mounting alert grows open like FieldError, so content below slides down. Its row opens
 * from `0fr` while its padding, border and margins grow with it. The tone bar then draws
 * down from the top.
 */
function Alert({
  className,
  tone,
  children,
  ...props
}: React.ComponentProps<"div"> & VariantProps<typeof alertVariants>) {
  return (
    <div
      data-slot="alert"
      data-tone={tone}
      role="alert"
      className={cn(alertVariants({ tone }), className)}
      {...props}
    >
      <span
        data-slot="alert-bar"
        aria-hidden="true"
        className={cn(
          "w-[3px] self-stretch rounded-full bg-(--alert-tone)",
          "origin-top transition-[scale,var(--theme-color-properties)] delay-draw duration-draw ease-out starting:scale-y-0"
        )}
      />
      <div
        data-slot="alert-body"
        className={cn(
          "group/alert-body grid min-h-0 min-w-0 grid-cols-[minmax(0,1fr)] items-start gap-x-2.5 gap-y-0.5",
          "has-[>svg]:grid-cols-[auto_minmax(0,1fr)]",
          "has-[>[data-slot=alert-action]]:grid-cols-[minmax(0,1fr)_auto]",
          "has-[>svg]:has-[>[data-slot=alert-action]]:grid-cols-[auto_minmax(0,1fr)_auto]",
          "*:[svg]:row-span-2 *:[svg]:mt-px *:[svg]:text-(--alert-tone) *:[svg:not([class*='size-'])]:size-4"
        )}
      >
        {children}
      </div>
    </div>
  )
}

function AlertTitle({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="alert-title"
      className={cn(
        "col-start-1 text-label font-bold group-has-[>svg]/alert-body:col-start-2",
        className
      )}
      {...props}
    />
  )
}

function AlertDescription({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="alert-description"
      className={cn(
        "col-start-1 text-caption text-muted-foreground text-pretty group-has-[>svg]/alert-body:col-start-2",
        "[&_a]:text-accent [&_a]:underline [&_a]:decoration-accent/40 [&_a]:underline-offset-4",
        "[&_p:not(:last-child)]:mb-2",
        className
      )}
      {...props}
    />
  )
}

function AlertAction({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="alert-action"
      className={cn(
        "col-start-2 row-span-2 row-start-1 flex items-center gap-2 self-center group-has-[>svg]/alert-body:col-start-3",
        className
      )}
      {...props}
    />
  )
}

export { Alert, AlertTitle, AlertDescription, AlertAction, alertVariants }
