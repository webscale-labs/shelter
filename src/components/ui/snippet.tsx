"use client"

import * as React from "react"

import { cn } from "@/lib/utils"
import { CopyButton } from "@/components/ui/copy-button"

const SnippetContext = React.createContext<{ prompt: string | null; flash: number }>({
  prompt: null,
  flash: 0,
})

/**
 * One line of a `Snippet`. Lines starting with `#` render as muted comments
 * and are left out of the copied text; set `comment` to override. Copied
 * lines wrap their text in `snippet-text`, which the copy flash tints.
 */
function SnippetLine({
  comment,
  className,
  children,
  ...props
}: React.ComponentProps<"div"> & { comment?: boolean }) {
  const { prompt, flash } = React.useContext(SnippetContext)
  const text = textOf(children)
  const isComment = comment ?? isCommentText(text)
  const copied = !isComment && text.trim() !== ""

  return (
    <div
      data-slot="snippet-line"
      data-comment={isComment || undefined}
      className={cn("min-h-4 whitespace-pre", isComment && "text-muted-foreground", className)}
      {...props}
    >
      {prompt && copied && (
        <span data-slot="snippet-prompt" aria-hidden className="text-muted-foreground select-none">
          {prompt}{" "}
        </span>
      )}
      {copied ? (
        <span data-slot="snippet-text" className="relative isolate">
          {flash > 0 && <SnippetFlash key={flash} />}
          {children}
        </span>
      ) : (
        children
      )}
    </div>
  )
}

/** Tints its parent like a selection when it mounts, then fades out. */
function SnippetFlash() {
  return (
    <span
      data-slot="snippet-flash"
      aria-hidden
      className="pointer-events-none absolute inset-0 -z-10 transition-[var(--theme-color-properties)] duration-flash ease-in starting:bg-flash"
    />
  )
}

/**
 * Read-only command or code field with a copy button.
 *
 * - One line: `<Snippet prompt>dogwoman clone dogwoman.example/nea/dogwoman</Snippet>`
 * - Several lines: pass `lines={[...]}` or `SnippetLine` children.
 *
 * `prompt` (`true` = `$`) prefixes command lines but is never copied.
 * The copy button copies command lines only; `copyValue` overrides that.
 * `copyButton="text"` shows a "Copy" text button instead of the icon.
 *
 * A copy tints the copied lines and fades the tint out. With `copyValue`,
 * the whole content area flashes. Long lines scroll, and the content fades
 * at whichever edge hides text.
 */
function Snippet({
  prompt,
  lines,
  copyValue,
  copyButton = "icon",
  onCopy,
  className,
  children,
  ...props
}: React.ComponentProps<"div"> & {
  prompt?: boolean | string
  lines?: string[]
  copyValue?: string
  copyButton?: "icon" | "text" | false
  onCopy?: (value: string) => void
}) {
  const items = toLines(lines, children)
  const multiline = items.length > 1
  const [flash, setFlash] = React.useState(0)
  const flashLines = copyValue == null
  const value =
    copyValue ??
    items
      .filter((line) => !line.comment && line.text.trim() !== "")
      .map((line) => line.text)
      .join("\n")
  const context = React.useMemo(
    () => ({ prompt: prompt === true ? "$" : prompt || null, flash: flashLines ? flash : 0 }),
    [prompt, flash, flashLines]
  )

  function handleCopy(copied: string) {
    setFlash((count) => count + 1)
    onCopy?.(copied)
  }

  return (
    <SnippetContext.Provider value={context}>
      <div
        data-slot="snippet"
        data-multiline={multiline || undefined}
        className={cn(
          "flex min-w-0 rounded-sm border border-border bg-secondary font-mono text-caption text-foreground",
          multiline ? "items-start" : "h-8 items-center",
          className
        )}
        {...props}
      >
        {/*
         * Code reads left to right, so its lines, prompt and scroll stay put in right-to-left text.
         * Its corners follow the frame, which `rtl:` still sees through the `dir` override.
         */}
        <div
          data-slot="snippet-content"
          dir="ltr"
          className={cn(
            "min-w-0 flex-1 self-stretch overflow-x-auto text-left scroll-fade-x [scrollbar-width:none]",
            "rounded-l-[inherit] last:rounded-r-[inherit]",
            "rtl:rounded-l-none rtl:rounded-r-[inherit] rtl:last:rounded-l-[inherit]"
          )}
        >
          <div
            data-slot="snippet-lines"
            className={cn(
              "relative isolate min-h-full w-max min-w-full",
              multiline ? "px-3 py-2.5" : "flex items-center px-2.5"
            )}
          >
            {!flashLines && flash > 0 && <SnippetFlash key={flash} />}
            {items.map((line) => line.element)}
          </div>
        </div>
        {copyButton && (
          <CopyButton
            value={value}
            onCopy={handleCopy}
            aria-label={copyButton === "icon" ? "Copy command" : undefined}
            className={cn(
              "shrink-0 hover:bg-secondary-hover",
              multiline ? "mt-1 me-1" : "me-px"
            )}
          >
            {copyButton === "text" ? "Copy" : undefined}
          </CopyButton>
        )}
      </div>
    </SnippetContext.Provider>
  )
}

type Line = { element: React.ReactElement; text: string; comment: boolean }

function toLines(lines: string[] | undefined, children: React.ReactNode): Line[] {
  const parts = React.Children.toArray(children)
  const lineElements = parts.filter(isSnippetLine)
  if (!lines && lineElements.length > 0) {
    return lineElements.map((element) => {
      const text = textOf(element.props.children)
      return { element, text, comment: element.props.comment ?? isCommentText(text) }
    })
  }

  const texts =
    lines ??
    (parts.every((part) => typeof part === "string" || typeof part === "number")
      ? parts.join("").replace(/^\n+|\n+$/g, "").split("\n")
      : undefined)
  if (texts) {
    return texts.map((text, index) => ({
      element: <SnippetLine key={index}>{text}</SnippetLine>,
      text,
      comment: isCommentText(text),
    }))
  }

  return [
    {
      element: (
        <SnippetLine key="line" comment={false}>
          {children}
        </SnippetLine>
      ),
      text: textOf(children),
      comment: false,
    },
  ]
}

function isSnippetLine(
  node: React.ReactNode
): node is React.ReactElement<React.ComponentProps<typeof SnippetLine>> {
  return React.isValidElement(node) && node.type === SnippetLine
}

function isCommentText(text: string) {
  return text.trimStart().startsWith("#")
}

function textOf(node: React.ReactNode): string {
  if (typeof node === "string" || typeof node === "number") return String(node)
  if (Array.isArray(node)) return node.map(textOf).join("")
  if (React.isValidElement<{ children?: React.ReactNode }>(node)) return textOf(node.props.children)
  return ""
}

export { Snippet, SnippetLine }
