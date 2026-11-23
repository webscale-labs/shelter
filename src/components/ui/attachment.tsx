"use client"

import * as React from "react"
import Cancel01Icon from "@hugeicons/core-free-icons/Cancel01Icon"
import Download01Icon from "@hugeicons/core-free-icons/Download01Icon"
import File01Icon from "@hugeicons/core-free-icons/File01Icon"
import RefreshIcon from "@hugeicons/core-free-icons/RefreshIcon"
import { HugeiconsIcon } from "@hugeicons/react"

import { Button } from "@/components/ui/button"
import { MiddleTruncate } from "@/components/ui/middle-truncate"
import { Progress } from "@/components/ui/progress"
import { extensionLength } from "@/lib/text-layout"
import { cn } from "@/lib/utils"

type AttachmentState = "pending" | "uploading" | "completed" | "error"

type AttachmentData = {
  name: string
  size?: number
  type?: string
  status?: AttachmentState
  /** Upload progress from the consumer, from 0 to 100. Omit for indeterminate progress. */
  progress?: number | null
  error?: string
}

const AttachmentContext = React.createContext<AttachmentData | null>(null)

function useAttachment() {
  const context = React.useContext(AttachmentContext)
  if (!context) throw new Error("Attachment parts must be inside Attachment.")
  return context
}

function formatFileSize(bytes: number) {
  if (bytes < 1024) return `${Math.max(0, Math.round(bytes))} B`
  const units = ["KB", "MB", "GB", "TB"]
  const exponent = Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), units.length)
  const value = bytes / 1024 ** exponent
  return `${new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 }).format(value)} ${units[exponent - 1]}`
}

function Attachment({
  name,
  size,
  type,
  status = "pending",
  progress,
  error,
  className,
  children,
  ...props
}: React.ComponentProps<"div"> & AttachmentData) {
  return (
    <AttachmentContext value={{ name, size, type, status, progress, error }}>
      <div
        data-slot="attachment"
        data-status={status}
        className={cn(
          "flex min-w-0 items-start gap-3 rounded-md border bg-card p-3 text-foreground",
          "transition-[var(--theme-color-properties)] duration-base ease-out",
          "data-[status=error]:border-destructive/40",
          className
        )}
        {...props}
      >
        {children}
      </div>
    </AttachmentContext>
  )
}

function AttachmentPreview({ src, alt = "", className, ...props }: React.ComponentProps<"img">) {
  const [failedSrc, setFailedSrc] = React.useState<string>()
  return (
    <span
      data-slot="attachment-preview"
      className={cn("flex size-10 shrink-0 items-center justify-center overflow-hidden rounded-sm border bg-secondary text-muted-foreground", className)}
    >
      {src && failedSrc !== src ? (
        <img
          src={src}
          alt={alt}
          className="size-full object-cover"
          {...props}
          onError={(event) => {
            setFailedSrc(src)
            props.onError?.(event)
          }}
        />
      ) : (
        <HugeiconsIcon icon={File01Icon} strokeWidth={1.5} className="size-5" aria-hidden />
      )}
    </span>
  )
}

function AttachmentContent({ className, ...props }: React.ComponentProps<"div">) {
  return <div data-slot="attachment-content" className={cn("flex min-w-0 flex-1 flex-col gap-1", className)} {...props} />
}

/**
 * A long name shortens from the middle and keeps its extension. Hover or keyboard focus widens
 * it to the full name, floating over the actions beside it. Pass `children` to replace the name
 * with your own end-truncated content.
 */
function AttachmentName({ className, children, ...props }: React.ComponentProps<"div">) {
  const { name } = useAttachment()
  if (children == null) {
    return (
      <div data-slot="attachment-name" className={cn("min-w-0 text-label font-bold", className)} {...props}>
        <MiddleTruncate keepEnd={extensionLength(name)} reveal>
          {name}
        </MiddleTruncate>
      </div>
    )
  }
  return (
    <div data-slot="attachment-name" title={name} className={cn("truncate text-label font-bold", className)} {...props}>
      {children}
    </div>
  )
}

function AttachmentMetadata({ className, children, ...props }: React.ComponentProps<"div">) {
  const { size, type, name } = useAttachment()
  const fileType = type || (name.includes(".") ? name.split(".").pop()?.toUpperCase() : undefined) || "File"
  return (
    <div data-slot="attachment-metadata" className={cn("truncate text-caption text-muted-foreground", className)} {...props}>
      {children ?? <>{size !== undefined && <>{formatFileSize(size)} · </>}{fileType}</>}
    </div>
  )
}

function AttachmentStatus({ className, children, ...props }: React.ComponentProps<"div">) {
  const { name, status, progress, error } = useAttachment()
  const value = progress == null ? null : Math.min(100, Math.max(0, progress))
  const labels = {
    pending: "Pending upload",
    uploading: value == null ? "Uploading…" : `Uploading · ${Math.round(value)}%`,
    completed: "Upload complete",
    error: error || "Upload failed. Try again.",
  }
  return (
    <div
      data-slot="attachment-status"
      className={cn("grid h-8 grid-rows-[1fr_6px] gap-1", className)}
      {...props}
    >
      <span
        role="status"
        aria-atomic="true"
        className={cn(
          "truncate text-caption text-muted-foreground transition-(--theme-color-properties) duration-base ease-out",
          status === "error" && "text-destructive",
          status === "completed" && "text-success"
        )}
        title={status === "error" ? error : undefined}
      >
        {children ?? labels[status ?? "pending"]}
      </span>
      <Progress
        value={status === "completed" ? 100 : value}
        tone={status === "error" ? "destructive" : "default"}
        successOnComplete={false}
        aria-label={`Upload progress for ${name}`}
        aria-hidden={status !== "uploading" && status !== "error"}
        className={cn(
          "transition-[opacity,var(--theme-color-properties)] duration-base ease-out",
          status !== "uploading" && status !== "error" && "invisible opacity-0",
          "motion-reduce:[&_[data-slot=progress-indicator]]:transition-none motion-reduce:[&_[data-slot=progress-indicator]]:animate-none",
          value == null && status !== "uploading" && "[&_[data-slot=progress-indicator]]:animate-none"
        )}
      />
    </div>
  )
}

function AttachmentActions({ className, ...props }: React.ComponentProps<"div">) {
  return <div data-slot="attachment-actions" className={cn("flex shrink-0 items-center gap-0.5", className)} {...props} />
}

function AttachmentDownload({ className, children, download, ...props }: React.ComponentProps<"a"> & { href: string }) {
  const { name } = useAttachment()
  return (
    <Button
      variant="ghost"
      size="icon"
      render={<a download={download ?? name} {...props} />}
      aria-label={`Download ${name}`}
      title={`Download ${name}`}
      className={className}
    >
      {children ?? <HugeiconsIcon icon={Download01Icon} strokeWidth={1.5} aria-hidden />}
    </Button>
  )
}

function AttachmentRemove({ children, ...props }: React.ComponentProps<typeof Button>) {
  const { name } = useAttachment()
  return (
    <Button type="button" variant="ghost" size="icon" aria-label={`Remove ${name}`} title={`Remove ${name}`} {...props}>
      {children ?? <HugeiconsIcon icon={Cancel01Icon} strokeWidth={1.5} aria-hidden />}
    </Button>
  )
}

/** Keep mounted to reserve its action slot while the attachment changes state. */
function AttachmentRetry({ className, children, ...props }: React.ComponentProps<typeof Button>) {
  const { name, status } = useAttachment()
  return (
    <Button
      type="button"
      variant="ghost"
      size="icon"
      aria-label={`Retry ${name}`}
      title={`Retry ${name}`}
      className={cn(status !== "error" && "invisible", className)}
      {...props}
    >
      {children ?? <HugeiconsIcon icon={RefreshIcon} strokeWidth={1.5} aria-hidden />}
    </Button>
  )
}

export {
  Attachment,
  AttachmentPreview,
  AttachmentContent,
  AttachmentName,
  AttachmentMetadata,
  AttachmentStatus,
  AttachmentActions,
  AttachmentDownload,
  AttachmentRemove,
  AttachmentRetry,
  formatFileSize,
  type AttachmentData,
  type AttachmentState,
}
