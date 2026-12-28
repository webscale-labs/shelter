"use client"

import * as React from "react"

import { cn } from "@/lib/utils"
import { CopyButton } from "@/components/ui/copy-button"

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
 * Read-only commands or code with a copy button, as `lines` or as text between the tags.
 *
 * `prompt` puts a `$` before each command. The button copies the commands alone, without prompts,
 * blank lines and the comments, which start with `#`. `copyButton="text"` shows it as "Copy"
 * instead of the icon. A copy tints the copied lines and fades the tint out. Long lines scroll,
 * and the content fades at whichever edge hides text.
 */
function Snippet({ prompt, lines, copyButton = "icon", className, children }: {
  prompt?: boolean
  lines?: string[]
  copyButton?: "icon" | "text"
  className?: string
  children?: string | string[]
}) {
  const [flash, setFlash] = React.useState(0)
  const shown = lines ?? [children].flat().join("").replace(/^\n+|\n+$/g, "").split("\n")
  const multiline = shown.length > 1
  const isComment = (line: string) => line.trimStart().startsWith("#")
  const isCopied = (line: string) => line.trim() !== "" && !isComment(line)

  return (
    <div
      data-slot="snippet"
      data-multiline={multiline || undefined}
      className={cn(
        "flex min-w-0 rounded-sm border border-border bg-secondary font-mono text-caption text-foreground",
        multiline ? "items-start" : "h-8 items-center",
        className
      )}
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
          "rounded-l-[inherit] rtl:rounded-l-none rtl:rounded-r-[inherit]"
        )}
      >
        <div
          data-slot="snippet-lines"
          className={cn(
            "relative isolate min-h-full w-max min-w-full",
            multiline ? "px-3 py-2.5" : "flex items-center px-2.5"
          )}
        >
          {shown.map((line, index) => (
            <div
              key={index}
              data-slot="snippet-line"
              className={cn("min-h-4 whitespace-pre", isComment(line) && "text-muted-foreground")}
            >
              {isCopied(line) ? (
                <>
                  {prompt && (
                    <span data-slot="snippet-prompt" aria-hidden className="text-muted-foreground select-none">
                      ${" "}
                    </span>
                  )}
                  <span data-slot="snippet-text" className="relative isolate">
                    {flash > 0 && <SnippetFlash key={flash} />}
                    {line}
                  </span>
                </>
              ) : (
                line
              )}
            </div>
          ))}
        </div>
      </div>
      <CopyButton
        value={shown.filter(isCopied).join("\n")}
        onCopy={() => setFlash((count) => count + 1)}
        aria-label={copyButton === "icon" ? "Copy command" : undefined}
        className={cn("shrink-0 hover:bg-secondary-hover", multiline ? "mt-1 me-1" : "me-px")}
      >
        {copyButton === "text" ? "Copy" : undefined}
      </CopyButton>
    </div>
  )
}

export { Snippet }
