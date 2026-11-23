"use client"

import * as React from "react"
import { cva, type VariantProps } from "class-variance-authority"

import { cn } from "@/lib/utils"
import { CollapsibleChevron } from "@/components/ui/collapsible"
import { CopyButton } from "@/components/ui/copy-button"

type WithClassName<Props> = Omit<Props, "className"> & { className?: string }

type CodeBlockContextValue = {
  size: "default" | "sm"
  flash: number
  onCopied: () => void
  contentId: string
  expanded: boolean
  setExpanded: (expanded: boolean) => void
  collapsible: boolean
  setCollapsible: (collapsible: boolean) => void
}

const CodeBlockContext = React.createContext<CodeBlockContextValue | null>(null)

/* Actions inside a header sit at its end; actions placed directly in the block float. */
const CodeBlockHeaderContext = React.createContext(false)

function useCodeBlock() {
  const context = React.useContext(CodeBlockContext)
  if (!context) throw new Error("CodeBlock parts must be rendered inside <CodeBlock>.")
  return context
}

const codeBlockVariants = cva(
  "group/code-block relative flex min-w-0 flex-col overflow-hidden rounded-md border text-start",
  {
    variants: {
      variant: {
        default: "border-border bg-secondary text-foreground",
        destructive: "border-destructive/40 bg-destructive/8 text-destructive",
      },
    },
    defaultVariants: { variant: "default" },
  }
)

/**
 * Shows code, terminal output and diffs. A copy flashes the code with `Snippet`'s tint.
 *
 * `expanded`, `defaultExpanded` and `onExpandedChange` hold the open state of a block whose
 * content sets `collapsedLines`. `CodeBlockExpand` toggles it.
 */
function CodeBlock({
  variant,
  size = "default",
  expanded: expandedProp,
  defaultExpanded = false,
  onExpandedChange,
  className,
  children,
  ...props
}: React.ComponentProps<"div"> &
  VariantProps<typeof codeBlockVariants> & {
    size?: "default" | "sm"
    expanded?: boolean
    defaultExpanded?: boolean
    onExpandedChange?: (expanded: boolean) => void
  }) {
  const [flash, setFlash] = React.useState(0)
  const [uncontrolledExpanded, setUncontrolledExpanded] = React.useState(defaultExpanded)
  const [collapsible, setCollapsible] = React.useState(false)
  const expanded = expandedProp ?? uncontrolledExpanded
  const contentId = React.useId()

  const context = React.useMemo<CodeBlockContextValue>(
    () => ({
      size,
      flash,
      onCopied: () => setFlash((count) => count + 1),
      contentId,
      expanded,
      setExpanded: (next) => {
        if (expandedProp === undefined) setUncontrolledExpanded(next)
        onExpandedChange?.(next)
      },
      collapsible,
      setCollapsible,
    }),
    [size, flash, contentId, expanded, expandedProp, onExpandedChange, collapsible]
  )

  return (
    <CodeBlockContext value={context}>
      <div
        data-slot="code-block"
        data-variant={variant ?? "default"}
        data-size={size}
        className={cn(codeBlockVariants({ variant }), className)}
        {...props}
      >
        {children}
      </div>
    </CodeBlockContext>
  )
}

function CodeBlockHeader({ className, ...props }: React.ComponentProps<"div">) {
  const { size } = useCodeBlock()

  return (
    <CodeBlockHeaderContext value={true}>
      <div
        data-slot="code-block-header"
        className={cn(
          "flex min-w-0 items-center gap-2 border-b border-inherit font-sans text-caption text-muted-foreground",
          "group-data-[variant=destructive]/code-block:text-destructive",
          size === "sm" ? "h-8 ps-2.5 pe-1" : "h-9 ps-3 pe-1",
          className
        )}
        {...props}
      />
    </CodeBlockHeaderContext>
  )
}

/* A filename or label with an optional leading icon. It is a block, so plain text truncates. */
function CodeBlockTitle({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="code-block-title"
      className={cn(
        "min-w-0 flex-1 truncate font-bold text-foreground group-data-[variant=destructive]/code-block:text-destructive",
        "[&>svg]:me-1.5 [&>svg]:inline-block [&>svg]:size-3.5 [&>svg]:align-[-0.15em] [&>svg]:opacity-70",
        className
      )}
      {...props}
    />
  )
}

/*
 * In a header the actions sit at its end. Placed directly in `CodeBlock`, they float at the
 * top end and fade in while the block is hovered or holds focus. Touch screens always show them.
 */
function CodeBlockActions({ className, ...props }: React.ComponentProps<"div">) {
  const inHeader = React.useContext(CodeBlockHeaderContext)

  return (
    <div
      data-slot="code-block-actions"
      data-floating={inHeader ? undefined : ""}
      className={cn(
        "flex shrink-0 items-center gap-0.5",
        inHeader
          ? "ms-auto"
          : [
              "absolute end-1 top-1 z-10 rounded-sm bg-secondary",
              "opacity-0 transition-opacity duration-fast ease-out pointer-coarse:opacity-100",
              "group-hover/code-block:opacity-100 group-hover/code-block:duration-base",
              "group-focus-within/code-block:opacity-100 group-focus-within/code-block:duration-base",
            ],
        className
      )}
      {...props}
    />
  )
}

/* Copies `value` and flashes the code it came from. */
function CodeBlockCopyButton({
  onCopy,
  className,
  ...props
}: React.ComponentProps<typeof CopyButton>) {
  const { onCopied } = useCodeBlock()

  return (
    <CopyButton
      data-slot="code-block-copy-button"
      aria-label="Copy code"
      onCopy={(value) => {
        onCopied()
        onCopy?.(value)
      }}
      className={cn("hover:bg-secondary-hover", className)}
      {...props}
    />
  )
}

/* Tints the code like a selection when it mounts, then fades out, as in `Snippet`. */
function CodeBlockFlash() {
  return (
    <span
      data-slot="code-block-flash"
      aria-hidden
      className="pointer-events-none absolute inset-0 -z-10 transition-[var(--theme-color-properties)] duration-flash ease-in starting:bg-flash"
    />
  )
}

const codeBlockLineVariants = cva(
  [
    "flex min-w-0 px-(--code-block-px) [counter-increment:code-block-line]",

    // The line number and the diff marker are pseudo-elements, so a selection never copies them.
    "before:order-first before:me-4 before:hidden before:w-(--code-block-gutter) before:shrink-0 before:text-end before:text-muted-foreground before:content-[counter(code-block-line)]",
    "in-data-line-numbers:before:block",
    "after:order-first after:hidden after:w-[2ch] after:shrink-0 after:content-['']",
    "in-data-diff:after:block",
  ],
  {
    variants: {
      variant: {
        default: "",
        added: "bg-success/12 after:text-success after:content-['+']",
        removed: "bg-destructive/10 after:text-destructive after:content-['−']",
        highlighted: "bg-accent-subtle/60 shadow-[inset_2px_0_var(--accent)]",
      },
    },
    defaultVariants: { variant: "default" },
  }
)

/*
 * One line of code. Children can be plain text or pre-highlighted token spans.
 * `added` and `removed` tint the line and mark it with `+` or `−`.
 */
function CodeBlockLine({
  variant,
  className,
  children,
  ...props
}: React.ComponentProps<"span"> & VariantProps<typeof codeBlockLineVariants>) {
  // A blank line holds a newline, so a copied selection keeps it.
  const blank = children === "" || React.Children.toArray(children).length === 0

  return (
    <span
      data-slot="code-block-line"
      data-variant={variant ?? "default"}
      className={cn(codeBlockLineVariants({ variant }), className)}
      {...props}
    >
      <span data-slot="code-block-line-content" className="min-h-lh min-w-0 flex-1">
        {blank ? "\n" : children}
      </span>
    </span>
  )
}

function isCodeBlockLine(
  node: React.ReactNode
): node is React.ReactElement<React.ComponentProps<typeof CodeBlockLine>> {
  return React.isValidElement(node) && node.type === CodeBlockLine
}

/*
 * The scrolling `pre`. A string child stays one text node unless `lineNumbers` splits it into
 * lines. The edges fade wherever code is hidden, in both directions.
 *
 * With `collapsedLines`, a block taller than that many lines plus one opens to that height,
 * and its height glides open and shut as `CodeBlockExpand` toggles it.
 */
function CodeBlockContent({
  wrap = false,
  lineNumbers = false,
  startLine = 1,
  collapsedLines,
  tabIndex = 0,
  className,
  style,
  children,
  ...props
}: WithClassName<React.ComponentProps<"pre">> & {
  wrap?: boolean
  lineNumbers?: boolean
  startLine?: number
  collapsedLines?: number
}) {
  const block = useCodeBlock()
  const preRef = React.useRef<HTMLPreElement>(null)
  const codeRef = React.useRef<HTMLElement>(null)
  const [heights, setHeights] = React.useState<{ full: number; collapsed: number; line: number } | null>(null)

  const parts = React.Children.toArray(children)
  const text = parts.every((part) => typeof part === "string" || typeof part === "number")
    ? parts.join("").replace(/\n$/, "")
    : null
  const lineElements = text === null ? parts.filter(isCodeBlockLine) : []
  const lines =
    text !== null && lineNumbers
      ? text.split("\n").map((line, index) => <CodeBlockLine key={index}>{line}</CodeBlockLine>)
      : null
  const lineCount = lines?.length ?? (lineElements.length || (text?.split("\n").length ?? 0))
  const plain = text !== null && !lines
  const diff = lineElements.some((line) => line.props.variant === "added" || line.props.variant === "removed")
  const lastNumber = String(startLine + Math.max(lineCount, 1) - 1)

  const { setCollapsible, expanded } = block

  // Measures the full code height and the height of `collapsedLines` lines.
  React.useLayoutEffect(() => {
    const code = codeRef.current
    if (!code || collapsedLines === undefined) {
      setHeights(null)
      return
    }
    const measure = () => {
      const box = getComputedStyle(code)
      const line = parseFloat(box.lineHeight) || 16
      setHeights({
        full: code.offsetHeight,
        collapsed: Math.round(collapsedLines * line + parseFloat(box.paddingTop)),
        line,
      })
    }
    measure()
    const observer = new ResizeObserver(measure)
    observer.observe(code)
    return () => observer.disconnect()
  }, [collapsedLines])

  // Hiding a single line saves no room, so a block collapses only when more than one is hidden.
  const collapsible = heights !== null && heights.full > heights.collapsed + heights.line

  React.useLayoutEffect(() => {
    setCollapsible(collapsible)
  }, [collapsible, setCollapsible])

  React.useEffect(() => () => setCollapsible(false), [setCollapsible])

  const collapsed = collapsible && !expanded

  // Collapsing again shows the top of the code.
  React.useEffect(() => {
    if (collapsed && preRef.current) preRef.current.scrollTop = 0
  }, [collapsed])

  return (
    <pre
      ref={preRef}
      id={block.contentId}
      dir="ltr"
      tabIndex={tabIndex}
      data-slot="code-block-content"
      data-collapsed={collapsed || undefined}
      className={cn(
        "relative min-h-0 overflow-auto font-mono scroll-fade-xy scrollbar-thin",
        "focus-ring outline-transparent focus-visible:outline-ring",
        "transition-[height,outline-width,outline-offset,var(--theme-color-properties)] duration-slow ease-out",
        "data-collapsed:overflow-y-hidden",
        block.size === "sm"
          ? "text-caption [--code-block-px:--spacing(2.5)]"
          : "text-caption leading-5 [--code-block-px:--spacing(3.5)]",
        "group-data-[variant=destructive]/code-block:text-destructive",
        className
      )}
      style={{
        height: collapsible && heights ? (expanded ? heights.full : heights.collapsed) : undefined,
        ...style,
      }}
      {...props}
    >
      {/* The flash sits beside the code, so selecting the code never picks it up. */}
      <div className={cn("relative isolate min-w-full", wrap ? "w-full" : "w-max")}>
        {block.flash > 0 && <CodeBlockFlash key={block.flash} />}
        <code
          ref={codeRef}
          data-slot="code-block-code"
          data-line-numbers={lineNumbers || undefined}
          data-diff={diff || undefined}
          data-wrap={wrap || undefined}
          className={cn(
            "block",
            block.size === "sm" ? "py-2" : "py-3",
            wrap ? "whitespace-pre-wrap wrap-anywhere" : "whitespace-pre",
            plain && "px-(--code-block-px)"
          )}
          style={
            {
              "--code-block-gutter": `${lastNumber.length}ch`,
              counterReset: `code-block-line ${startLine - 1}`,
            } as React.CSSProperties
          }
        >
          {lines ?? children}
        </code>
      </div>
    </pre>
  )
}

function CodeBlockFooter({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="code-block-footer"
      className={cn("flex min-w-0 items-center justify-center border-t border-inherit p-1", className)}
      {...props}
    />
  )
}

/*
 * Opens and shuts content that sets `collapsedLines`. It renders nothing while the code fits.
 * The chevron flips up for "show less", like `CollapsibleChevron`'s `expand` variant.
 */
function CodeBlockExpand({
  className,
  moreLabel = "Show more",
  lessLabel = "Show less",
  onClick,
  ...props
}: Omit<React.ComponentProps<"button">, "children"> & { moreLabel?: string; lessLabel?: string }) {
  const { expanded, setExpanded, collapsible, contentId } = useCodeBlock()
  if (!collapsible) return null

  return (
    <button
      type="button"
      data-slot="code-block-expand"
      data-panel-open={expanded ? "" : undefined}
      aria-expanded={expanded}
      aria-controls={contentId}
      onClick={(event) => {
        onClick?.(event)
        if (!event.defaultPrevented) setExpanded(!expanded)
      }}
      className={cn(
        "group/collapsible-trigger inline-flex h-7 items-center gap-1 rounded-sm px-2 font-sans text-caption text-muted-foreground",
        "focus-ring outline-transparent focus-visible:outline-ring hover:bg-secondary-hover hover:text-foreground",
        "transition-[outline-width,outline-offset,var(--theme-color-properties)] duration-base ease-out",
        className
      )}
      {...props}
    >
      {/* Both labels share one cell, so the button keeps its width. */}
      <span className="grid">
        <span aria-hidden={expanded || undefined} className={cn("col-start-1 row-start-1", expanded && "invisible")}>
          {moreLabel}
        </span>
        <span aria-hidden={!expanded || undefined} className={cn("col-start-1 row-start-1", !expanded && "invisible")}>
          {lessLabel}
        </span>
      </span>
      <CollapsibleChevron variant="expand" className="size-3.5" />
    </button>
  )
}

export {
  CodeBlock,
  CodeBlockActions,
  CodeBlockContent,
  CodeBlockCopyButton,
  CodeBlockExpand,
  CodeBlockFooter,
  CodeBlockHeader,
  CodeBlockLine,
  CodeBlockTitle,
  codeBlockLineVariants,
  codeBlockVariants,
}
