"use client"

import * as React from "react"
import { Tabs as TabsPrimitive } from "@base-ui/react/tabs"
import { cva, type VariantProps } from "class-variance-authority"

import { AnimatedNumber } from "@/components/ui/animated-number"
import { cn } from "@/lib/utils"

type TabsVariant = "line" | "segmented"
type TabsSize = "default" | "lg" | "xl"

// Our parts merge classes with `cn`, so they take string classNames only.
type WithClassName<Props> = Omit<Props, "className"> & { className?: string }

const TabsListContext = React.createContext<{ variant: TabsVariant; size: TabsSize }>({
  variant: "line",
  size: "default",
})

// `size` steps the segmented pill up: `lg` (32px tabs) and `xl` (40px tabs). Line tabs keep one size.
const tabsListVariants = cva("relative flex", {
  variants: {
    variant: {
      line: "w-full items-stretch gap-4 border-b",
      segmented: "isolate w-fit items-center rounded-md bg-secondary",
    },
    size: {
      default: "",
      lg: "",
      xl: "",
    },
  },
  compoundVariants: [
    { variant: "segmented", size: "default", className: "gap-0.5 p-0.5" },
    { variant: "segmented", size: "lg", className: "gap-0.5 p-1" },
    { variant: "segmented", size: "xl", className: "gap-1 p-1" },
  ],
  defaultVariants: {
    variant: "line",
    size: "default",
  },
})

const tabsTriggerVariants = cva(
  [
    "group/tabs-trigger relative inline-flex shrink-0 items-center justify-center gap-1.5 whitespace-nowrap rounded-sm text-label select-none",
    "text-muted-foreground hover:text-foreground data-active:text-foreground",
    "focus-ring outline-transparent focus-visible:outline-ring",
    "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
    "data-disabled:pointer-events-none data-disabled:text-disabled-foreground",
    "[&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4",
  ],
  {
    variants: {
      variant: {
        line: "h-9 px-1.5 font-display",
        segmented: "font-sans",
      },
      size: {
        default: "",
        lg: "",
        xl: "",
      },
    },
    compoundVariants: [
      { variant: "segmented", size: "default", className: "h-7 px-3" },
      { variant: "segmented", size: "lg", className: "h-8 px-3" },
      { variant: "segmented", size: "xl", className: "h-10 px-4" },
    ],
    defaultVariants: {
      variant: "line",
      size: "default",
    },
  }
)

// Positioned from the active tab's offsets; the transition is the sliding motion.
const tabsIndicatorVariants = cva(
  [
    "pointer-events-none absolute top-0 left-0",
    "w-(--active-tab-width) translate-x-(--active-tab-left)",
    "transition-[translate,width,height,var(--theme-color-properties)] duration-slower ease-out",
  ],
  {
    variants: {
      variant: {
        // Straddles the bottom edge of the active tab, covering the list border. Forced colours
        // paint backgrounds as Canvas, so there it takes a system colour.
        line: "h-0.5 translate-y-[calc(var(--active-tab-top)_+_var(--active-tab-height)_-_1px)] bg-accent forced-colors:bg-[Highlight]",

        // Sits under every trigger's label: the list isolates, the pill goes negative.
        segmented:
          "-z-10 h-(--active-tab-height) translate-y-(--active-tab-top) rounded-sm border bg-background",
      },
    },
    defaultVariants: {
      variant: "line",
    },
  }
)

const tabsCountVariants = cva(
  "tabular-nums text-caption text-muted-foreground group-data-disabled/tabs-trigger:text-disabled-foreground",
  {
    variants: {
      variant: {
        line: "font-sans",
        segmented: [
          "inline-flex h-4 min-w-4 items-center justify-center rounded-full bg-secondary-hover px-1 font-sans",
          "transition-(--theme-color-properties) duration-base ease-out group-data-active/tabs-trigger:bg-secondary",
        ],
      },
    },
    defaultVariants: {
      variant: "line",
    },
  }
)

function Tabs({
  className,
  orientation = "horizontal",
  ...props
}: WithClassName<TabsPrimitive.Root.Props>) {
  return (
    <TabsPrimitive.Root
      data-slot="tabs"
      orientation={orientation}
      className={cn("group/tabs flex gap-3 data-[orientation=horizontal]:flex-col", className)}
      {...props}
    />
  )
}

function TabsList({
  className,
  variant = "line",
  size = "default",
  children,
  ...props
}: WithClassName<TabsPrimitive.List.Props> & VariantProps<typeof tabsListVariants>) {
  const resolvedVariant = variant ?? "line"
  const resolvedSize = size ?? "default"
  const context = React.useMemo(
    () => ({ variant: resolvedVariant, size: resolvedSize }),
    [resolvedVariant, resolvedSize]
  )

  return (
    <TabsListContext value={context}>
      <TabsPrimitive.List
        data-slot="tabs-list"
        data-variant={resolvedVariant}
        data-size={resolvedSize}
        className={cn(tabsListVariants({ variant: resolvedVariant, size: resolvedSize }), className)}
        {...props}
      >
        {children}
        <TabsPrimitive.Indicator
          aria-hidden
          data-slot="tabs-indicator"
          className={tabsIndicatorVariants({ variant: resolvedVariant })}
        />
      </TabsPrimitive.List>
    </TabsListContext>
  )
}

function TabsTrigger({ className, ...props }: WithClassName<TabsPrimitive.Tab.Props>) {
  const { variant, size } = React.useContext(TabsListContext)

  return (
    <TabsPrimitive.Tab
      data-slot="tabs-trigger"
      className={cn(tabsTriggerVariants({ variant, size }), className)}
      {...props}
    />
  )
}

// Counts roll through AnimatedNumber when they change. `format` turns the number into text.
// Inika's old-style figures sit low in the segmented pill, so they lift 0.125em to look centred.
function TabsCount({
  className,
  value,
  format,
  ...props
}: Omit<React.ComponentProps<"span">, "children"> &
  Pick<React.ComponentProps<typeof AnimatedNumber>, "value" | "format">) {
  const { variant } = React.useContext(TabsListContext)

  return (
    <span data-slot="tabs-count" className={cn(tabsCountVariants({ variant }), className)} {...props}>
      <AnimatedNumber
        value={value}
        format={format}
        className={variant === "segmented" ? "-translate-y-[0.125em]" : undefined}
      />
    </span>
  )
}

function TabsContent({ className, ...props }: WithClassName<TabsPrimitive.Panel.Props>) {
  return (
    <TabsPrimitive.Panel
      data-slot="tabs-content"
      className={cn(
        "flex-1 rounded-sm outline-2 outline-offset-2 outline-transparent focus-visible:outline-ring",
        // Forced colours would paint the transparent ring, so it rests at no width there.
        "forced-colors:not-focus-visible:outline-0",
        "transition-[opacity,translate,var(--theme-color-properties)] duration-slow ease-out",

        // The incoming panel arrives from the side of the newly picked tab. A first render rises 2px.
        "data-starting-style:opacity-0",
        "data-starting-style:data-[activation-direction=none]:translate-y-[2px]",
        "data-starting-style:data-[activation-direction=right]:translate-x-1.5",
        "data-starting-style:data-[activation-direction=left]:-translate-x-1.5",
        "data-starting-style:data-[activation-direction=down]:translate-y-1.5",
        "data-starting-style:data-[activation-direction=up]:-translate-y-1.5",

        // The outgoing panel leaves at once so it never stacks above the incoming one.
        "data-ending-style:hidden",
        className
      )}
      {...props}
    />
  )
}

export {
  Tabs,
  TabsList,
  TabsTrigger,
  TabsCount,
  TabsContent,
  tabsListVariants,
  tabsTriggerVariants,
  tabsIndicatorVariants,
  tabsCountVariants,
}
