"use client"

import * as React from "react"
import { Button as ButtonPrimitive } from "@base-ui/react/button"
import Upload01Icon from "@hugeicons/core-free-icons/Upload01Icon"
import { HugeiconsIcon } from "@hugeicons/react"

import { buttonVariants } from "@/components/ui/button"
import { cn } from "@/lib/utils"

type FileUploadRejection = {
  file: File
  code: "invalid-type" | "file-too-large" | "too-many-files" | "duplicate"
  message: string
}

type FileUploadChangeDetails = {
  source: "picker" | "drop" | "remove" | "clear"
  addedFiles: File[]
  rejections: FileUploadRejection[]
}

type FileUploadProps = Omit<React.ComponentProps<"div">, "defaultValue" | "onChange"> & {
  files?: File[]
  defaultFiles?: File[]
  onFilesChange?: (files: File[], details: FileUploadChangeDetails) => void
  onReject?: (rejections: FileUploadRejection[]) => void
  accept?: string
  multiple?: boolean
  disabled?: boolean
  /** Maximum size in bytes for each selected file. */
  maxSize?: number
  maxFiles?: number
  inputRef?: React.Ref<HTMLInputElement>
  inputLabel?: string
}

type FileUploadContextValue = {
  files: File[]
  disabled: boolean
  accept?: string
  multiple: boolean
  rejections: FileUploadRejection[]
  announcement: string
  feedbackId: string
  openPicker: () => void
  selectFiles: (files: File[], source: "picker" | "drop") => void
  removeFile: (file: File) => void
  clear: () => void
}

const FileUploadContext = React.createContext<FileUploadContextValue | null>(null)

function useFileUpload() {
  const context = React.useContext(FileUploadContext)
  if (!context) throw new Error("FileUpload parts must be inside FileUpload.")
  return context
}

function acceptsFile(file: File, accept?: string) {
  const tokens = accept?.split(",").map((token) => token.trim().toLowerCase()).filter(Boolean)
  if (!tokens?.length) return true
  const name = file.name.toLowerCase()
  const type = file.type.toLowerCase()
  return tokens.some((token) => {
    if (token.startsWith(".")) return name.endsWith(token)
    if (token.endsWith("/*")) return type.startsWith(token.slice(0, -1))
    return type === token
  })
}

/** Owns local selection only. Consumers own previews, transport, progress, and upload errors. */
function FileUpload({
  files: controlledFiles,
  defaultFiles = [],
  onFilesChange,
  onReject,
  accept,
  multiple = false,
  disabled = false,
  maxSize,
  maxFiles,
  inputRef,
  inputLabel = "Choose files",
  className,
  children,
  ...props
}: FileUploadProps) {
  const [internalFiles, setInternalFiles] = React.useState(defaultFiles)
  const [rejections, setRejections] = React.useState<FileUploadRejection[]>([])
  const [announcement, setAnnouncement] = React.useState("")
  const pickerRef = React.useRef<HTMLInputElement | null>(null)
  const feedbackId = React.useId()
  const files = controlledFiles ?? internalFiles

  function change(next: File[], details: FileUploadChangeDetails) {
    if (controlledFiles === undefined) setInternalFiles(next)
    onFilesChange?.(next, details)
  }

  function selectFiles(incoming: File[], source: "picker" | "drop") {
    if (disabled || incoming.length === 0) return
    const addedFiles: File[] = []
    const rejected: FileUploadRejection[] = []
    const limit = multiple ? Math.max(0, maxFiles ?? Infinity) : Math.min(1, Math.max(0, maxFiles ?? 1))
    const retained = multiple ? files : []

    for (const file of incoming) {
      const duplicate = [...retained, ...addedFiles].some((selected) =>
        selected.name === file.name && selected.size === file.size && selected.lastModified === file.lastModified && selected.type === file.type
      )
      let rejection: Omit<FileUploadRejection, "file"> | undefined
      if (!acceptsFile(file, accept)) {
        rejection = { code: "invalid-type", message: `Choose a file matching ${accept}.` }
      } else if (maxSize !== undefined && file.size > maxSize) {
        rejection = { code: "file-too-large", message: `Choose a file no larger than ${new Intl.NumberFormat().format(maxSize)} bytes.` }
      } else if (duplicate) {
        rejection = { code: "duplicate", message: "This file is already selected. Remove it before selecting it again." }
      } else if (retained.length + addedFiles.length >= limit) {
        rejection = {
          code: "too-many-files",
          message: multiple ? `Select at most ${limit} files. Remove a selected file to make room.` : "Choose one file at a time.",
        }
      }
      if (rejection) rejected.push({ file, ...rejection })
      else addedFiles.push(file)
    }

    setRejections(rejected)
    setAnnouncement(addedFiles.length ? `${addedFiles.length} ${addedFiles.length === 1 ? "file" : "files"} selected.` : "No files were added.")
    if (addedFiles.length) change([...retained, ...addedFiles], { source, addedFiles, rejections: rejected })
    if (rejected.length) onReject?.(rejected)
  }

  function removeFile(file: File) {
    if (disabled || !files.includes(file)) return
    change(files.filter((selected) => selected !== file), { source: "remove", addedFiles: [], rejections: [] })
    setRejections([])
    setAnnouncement(`${file.name} removed.`)
  }

  function clear() {
    if (disabled || !files.length) return
    change([], { source: "clear", addedFiles: [], rejections: [] })
    setRejections([])
    setAnnouncement("All selected files removed.")
  }

  return (
    <FileUploadContext value={{
      files,
      disabled,
      accept,
      multiple,
      rejections,
      announcement,
      feedbackId,
      openPicker: () => {
        if (!disabled) pickerRef.current?.click()
      },
      selectFiles,
      removeFile,
      clear,
    }}>
      <div data-slot="file-upload" data-disabled={disabled || undefined} className={cn("flex flex-col gap-3", className)} {...props}>
        <input
          data-slot="file-upload-input"
          type="file"
          hidden
          aria-label={inputLabel}
          accept={accept}
          multiple={multiple}
          disabled={disabled}
          ref={(node) => {
            pickerRef.current = node
            if (typeof inputRef === "function") return inputRef(node)
            if (inputRef) inputRef.current = node
          }}
          onChange={(event) => {
            const selected = Array.from(event.currentTarget.files ?? [])
            // Clear the native value before callbacks so removing and reselecting the same file works.
            event.currentTarget.value = ""
            selectFiles(selected, "picker")
          }}
        />
        {children}
      </div>
    </FileUploadContext>
  )
}

function FileUploadDropzone({
  className,
  children,
  disabled: locallyDisabled,
  onClick,
  onDragEnter,
  onDragLeave,
  onDragOver,
  onDrop,
  ...props
}: Omit<ButtonPrimitive.Props, "className"> & { className?: string }) {
  const context = useFileUpload()
  const disabled = context.disabled || locallyDisabled
  const [dragging, setDragging] = React.useState(false)
  const dragDepth = React.useRef(0)

  React.useEffect(() => {
    if (disabled) {
      dragDepth.current = 0
      setDragging(false)
    }
  }, [disabled])

  return (
    <ButtonPrimitive
      type="button"
      data-slot="file-upload-dropzone"
      data-dragging={dragging && !disabled || undefined}
      disabled={disabled}
      aria-describedby={context.feedbackId}
      className={cn(
        "flex min-h-32 w-full flex-col items-center justify-center gap-2 rounded-lg border border-dashed bg-background p-5 text-center text-label text-foreground",
        "focus-ring outline-transparent focus-visible:outline-ring",
        "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
        "hover:border-accent/50 hover:bg-secondary/40 data-dragging:border-accent data-dragging:bg-accent/5",
        "disabled:cursor-not-allowed disabled:border-border disabled:bg-disabled disabled:text-disabled-foreground",
        className
      )}
      {...props}
      onClick={(event) => {
        onClick?.(event)
        if (!event.defaultPrevented && !disabled) context.openPicker()
      }}
      onDragEnter={(event) => {
        onDragEnter?.(event)
        if (!event.dataTransfer.types.includes("Files")) return
        event.preventDefault()
        if (disabled) return
        dragDepth.current += 1
        setDragging(true)
      }}
      onDragLeave={(event) => {
        onDragLeave?.(event)
        dragDepth.current = Math.max(0, dragDepth.current - 1)
        if (!dragDepth.current) setDragging(false)
      }}
      onDragOver={(event) => {
        onDragOver?.(event)
        if (!event.dataTransfer.types.includes("Files")) return
        event.preventDefault()
        event.dataTransfer.dropEffect = disabled ? "none" : "copy"
      }}
      onDrop={(event) => {
        onDrop?.(event)
        const prevented = event.defaultPrevented
        event.preventDefault()
        dragDepth.current = 0
        setDragging(false)
        if (!disabled && !prevented) context.selectFiles(Array.from(event.dataTransfer.files), "drop")
      }}
    >
      {children ?? <>
        <HugeiconsIcon icon={Upload01Icon} strokeWidth={1.5} className="size-5 text-muted-foreground" aria-hidden />
        <span className="font-bold">Choose {context.multiple ? "files" : "a file"} or drop {context.multiple ? "them" : "it"} here</span>
        <span className="text-caption text-muted-foreground">{context.accept ? `Accepted formats: ${context.accept}` : "Any file type"}</span>
      </>}
    </ButtonPrimitive>
  )
}

function FileUploadTrigger({ className, disabled, onClick, children, ...props }: Omit<ButtonPrimitive.Props, "className"> & { className?: string }) {
  const context = useFileUpload()
  return (
    <ButtonPrimitive
      type="button"
      data-slot="file-upload-trigger"
      className={cn(buttonVariants({ variant: "secondary" }), className)}
      disabled={context.disabled || disabled}
      aria-describedby={context.feedbackId}
      {...props}
      onClick={(event) => {
        onClick?.(event)
        if (!event.defaultPrevented && !disabled) context.openPicker()
      }}
    >
      {children ?? "Choose files"}
    </ButtonPrimitive>
  )
}

function FileUploadFeedback({ className, ...props }: React.ComponentProps<"div">) {
  const { rejections, announcement, feedbackId } = useFileUpload()
  return (
    <div
      data-slot="file-upload-feedback"
      id={feedbackId}
      role="status"
      aria-atomic="true"
      className={cn("text-caption text-muted-foreground empty:hidden", className)}
      {...props}
    >
      {announcement && <p>{announcement}</p>}
      {rejections.length > 0 && <ul className="mt-1 flex flex-col gap-1 text-destructive">
        {rejections.map((rejection, index) => <li key={index}>{rejection.file.name} — {rejection.message}</li>)}
      </ul>}
    </div>
  )
}

function FileUploadList({ className, ...props }: React.ComponentProps<"div">) {
  return <div data-slot="file-upload-list" role="list" className={cn("flex flex-col gap-2", className)} {...props} />
}

export {
  FileUpload,
  FileUploadDropzone,
  FileUploadTrigger,
  FileUploadFeedback,
  FileUploadList,
  useFileUpload,
  type FileUploadProps,
  type FileUploadRejection,
  type FileUploadChangeDetails,
}
