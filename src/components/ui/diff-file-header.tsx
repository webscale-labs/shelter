"use client"

import * as React from "react"
import ArrowRight01Icon from "@hugeicons/core-free-icons/ArrowRight01Icon"
import BinaryCodeIcon from "@hugeicons/core-free-icons/BinaryCodeIcon"
import FileAddIcon from "@hugeicons/core-free-icons/FileAddIcon"
import FileEditIcon from "@hugeicons/core-free-icons/FileEditIcon"
import FileExportIcon from "@hugeicons/core-free-icons/FileExportIcon"
import FileRemoveIcon from "@hugeicons/core-free-icons/FileRemoveIcon"
import GitMergeIcon from "@hugeicons/core-free-icons/GitMergeIcon"
import { HugeiconsIcon } from "@hugeicons/react"

import { Checkbox } from "@/components/ui/checkbox"
import { CollapsibleChevron } from "@/components/ui/collapsible"
import { MiddleTruncate } from "@/components/ui/middle-truncate"
import { plural } from "@/lib/format"
import { cn } from "@/lib/utils"

type DiffFileStatus = "added" | "modified" | "deleted" | "renamed" | "binary"

/** The header also shows conflicted files, which ConflictView renders. */
type DiffFileHeaderStatus = DiffFileStatus | "conflict"

const STATUS: Record<DiffFileHeaderStatus, { label: string; icon: typeof FileAddIcon; className: string }> = {
  added: { label: "Added", icon: FileAddIcon, className: "text-success" },
  modified: { label: "Modified", icon: FileEditIcon, className: "text-warning-text" },
  deleted: { label: "Deleted", icon: FileRemoveIcon, className: "text-destructive" },
  renamed: { label: "Renamed", icon: FileExportIcon, className: "text-accent" },
  binary: { label: "Binary", icon: BinaryCodeIcon, className: "text-muted-foreground" },
  conflict: { label: "Conflicted", icon: GitMergeIcon, className: "text-conflict" },
}

type DiffFileHeaderProps = Omit<React.ComponentProps<"div">, "children"> & {
  status: DiffFileHeaderStatus
  path: string
  oldPath?: string
  additions?: number
  deletions?: number
  /** Leave undefined to hide the Viewed checkbox. */
  viewed?: boolean
  onViewedChange?: (viewed: boolean) => void
  /** Leave undefined for a header that can't collapse its file. */
  collapsed?: boolean
  onCollapsedChange?: (collapsed: boolean) => void
  /** Labels after the path, such as "formatting only" or "moved". */
  meta?: React.ReactNode
  /** Extra controls before the Viewed checkbox, such as ConflictView's mode toggle. */
  actions?: React.ReactNode
}

/**
 * A diff file's title row: status icon, path (`oldPath → path` for renames, shortened from the
 * middle when long), meta labels, +N −M counts, actions and a Viewed checkbox. The status is
 * spelled out for screen readers, and pressing the path collapses or expands the file.
 */
function DiffFileHeader({
  status,
  path,
  oldPath,
  additions,
  deletions,
  viewed,
  onViewedChange,
  collapsed,
  onCollapsedChange,
  meta,
  actions,
  className,
  ...props
}: DiffFileHeaderProps) {
  const { label, icon, className: statusClassName } = STATUS[status]
  const collapsible = collapsed !== undefined
  const renamed = oldPath != null && oldPath !== path

  const title = (
    <>
      {collapsible && <CollapsibleChevron variant="disclosure" className="size-3.5" />}
      <HugeiconsIcon
        icon={icon}
        strokeWidth={1.8}
        aria-hidden
        className={cn("size-4 shrink-0 transition-[var(--theme-color-properties)]", statusClassName)}
      />
      <span className="sr-only">{label}: </span>
      <span
        data-slot="diff-file-path"
        // Paths read left to right like code, even inside right-to-left pages.
        dir="ltr"
        className={cn(
          "flex min-w-0 items-center gap-1 font-display text-label",
          "transition-[var(--theme-color-properties)] duration-base ease-out",
          viewed ? "text-muted-foreground" : "text-foreground"
        )}
      >
        {renamed && (
          <>
            <MiddleTruncate keepEnd={12} className="min-w-0 shrink text-muted-foreground">
              {oldPath}
            </MiddleTruncate>
            <HugeiconsIcon icon={ArrowRight01Icon} strokeWidth={2} aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />
            <span className="sr-only"> to </span>
          </>
        )}
        <MiddleTruncate keepEnd={12} className="min-w-0 shrink">
          {path}
        </MiddleTruncate>
      </span>
    </>
  )

  return (
    <div
      data-slot="diff-file-header"
      data-status={status}
      data-viewed={viewed || undefined}
      className={cn("flex min-h-11 min-w-0 items-center gap-2 bg-card px-2 py-1.5", className)}
      {...props}
    >
      {collapsible ? (
        <button
          type="button"
          data-slot="diff-file-toggle"
          aria-expanded={!collapsed}
          data-panel-open={!collapsed || undefined}
          onClick={() => onCollapsedChange?.(!collapsed)}
          className={cn(
            "group/collapsible-trigger flex min-w-0 items-center gap-1.5 rounded-sm px-1.5 py-1 text-start",
            "focus-ring outline-transparent focus-visible:outline-ring hover:bg-secondary",
            "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out"
          )}
        >
          {title}
        </button>
      ) : (
        <div data-slot="diff-file-title" className="flex min-w-0 items-center gap-1.5 px-1.5 py-1">
          {title}
        </div>
      )}

      {meta != null && (
        <div data-slot="diff-file-meta" className="flex shrink-0 items-center gap-1">
          {meta}
        </div>
      )}

      <div className="ms-auto flex shrink-0 items-center gap-3">
        {(additions != null || deletions != null) && (
          <span data-slot="diff-file-counts" className="flex items-center gap-1.5 font-mono text-caption tabular-nums">
            {/* Success is 4.0:1 on sand, so the counts use the syntax green and red that hold 4.5:1. */}
            {additions != null && (
              <span aria-hidden className="text-syntax-string">
                +{additions.toLocaleString()}
              </span>
            )}
            {deletions != null && (
              <span aria-hidden className="text-syntax-constant">
                −{deletions.toLocaleString()}
              </span>
            )}
            <span className="sr-only">
              {[
                additions != null && `${additions.toLocaleString()} ${plural(additions, "addition")}`,
                deletions != null && `${deletions.toLocaleString()} ${plural(deletions, "deletion")}`,
              ]
                .filter(Boolean)
                .join(", ")}
            </span>
          </span>
        )}
        {actions}
        {viewed !== undefined && (
          <label
            data-slot="diff-file-viewed"
            className="flex cursor-pointer items-center gap-1.5 rounded-sm px-1.5 py-1 text-caption text-muted-foreground select-none transition-[var(--theme-color-properties)] duration-base ease-out hover:bg-secondary"
          >
            <Checkbox checked={viewed} onCheckedChange={(checked) => onViewedChange?.(checked)} />
            Viewed
          </label>
        )}
      </div>
    </div>
  )
}

export { DiffFileHeader, type DiffFileHeaderProps, type DiffFileHeaderStatus, type DiffFileStatus }
