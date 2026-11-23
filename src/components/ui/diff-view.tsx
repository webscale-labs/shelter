"use client"

import * as React from "react"
import {
  parseDiffFromFile,
  parsePatchFiles,
  type DiffLineAnnotation,
  type FileDiffMetadata,
  type SelectedLineRange,
} from "@pierre/diffs"
import { FileDiff as PierreFileDiff, type FileDiffOptions } from "@pierre/diffs/react"

import { Button } from "@/components/ui/button"
import { useConflictView, type ConflictFile } from "@/components/ui/conflict-view"
import { DiffFileHeader, type DiffFileStatus } from "@/components/ui/diff-file-header"
import {
  DIFF_CSS,
  DIFF_VARIABLES,
  DOGWOMAN_SHIKI_THEME_NAME,
  enhanceExpandButtons,
  flashElements,
  prefersReducedMotion,
  useHighlighterReady,
} from "@/lib/diffs"
import { cn, durationMs } from "@/lib/utils"

/* ---------------------------------------------------------------------------------------------
 * Types
 * ------------------------------------------------------------------------------------------- */

/**
 * One file of a diff. `patch` is a unified diff for this file and the primary input, because the
 * server shapes the hunks. `oldContents` and `newContents` are the alternative: the diff is then
 * computed from the two versions.
 */
type DiffFileData = {
  path: string
  oldPath?: string
  status: DiffFileStatus
  patch?: string
  oldContents?: string
  newContents?: string
  /** Labels for the header's meta slot, such as "formatting only" or "moved". */
  meta?: React.ReactNode
  /** A jj conflict in this file. The file then renders ConflictView as its body instead of a diff. */
  conflict?: ConflictFile
  /** The change the file belongs to, named in the conflict help line. */
  changeId?: string
}

type DiffSide = "additions" | "deletions"

/**
 * Anything hosted between lines, such as a review thread. `lineNumber: 0` places it above line 1
 * as a file-level annotation. `id` must be stable across renders.
 */
type DiffAnnotation<T> = { id: string; side: DiffSide; lineNumber: number; data: T }

type DiffSelection = { path: string; side: DiffSide; startLine: number; endLine: number }

type DiffLayout = "stacked" | "split"

type DiffLineDiffType = "word-alt" | "word" | "char" | "none"

type PierreOptions = FileDiffOptions<DiffAnnotation<unknown>, undefined>
type TokenHandler = NonNullable<PierreOptions["onTokenEnter"]>

/* Matches Collapsible: Tailwind's ease-out, the slow token to open and base to close. */
const EASE_OUT = "cubic-bezier(0, 0, 0.2, 1)"

const WIDE_QUERY = "(min-width: 1024px)"

/* ---------------------------------------------------------------------------------------------
 * Diff data
 * ------------------------------------------------------------------------------------------- */

function parseFile(file: DiffFileData): FileDiffMetadata | null {
  if (file.status === "binary") return null
  if (file.patch != null) {
    for (const patch of parsePatchFiles(file.patch)) {
      const parsed = patch.files[0]
      if (parsed) return parsed
    }
    return null
  }
  if (file.oldContents == null && file.newContents == null) return null
  return parseDiffFromFile(
    file.oldContents == null ? null : { name: file.oldPath ?? file.path, contents: file.oldContents },
    file.newContents == null ? null : { name: file.path, contents: file.newContents }
  )
}

function countChanges(diff: FileDiffMetadata | null) {
  let additions = 0
  let deletions = 0
  for (const hunk of diff?.hunks ?? []) {
    additions += hunk.additionLines
    deletions += hunk.deletionLines
  }
  return { additions, deletions }
}

/*
 * The first changed line of each hunk, as "d12" (old line 12) or "a14" (new line 14). Unified
 * layouts show a change block's deletions first, so a block with deletions points at them.
 */
function hunkTargets(diff: FileDiffMetadata | null) {
  return (diff?.hunks ?? [])
    .map((hunk) => {
      let addition = hunk.additionStart
      let deletion = hunk.deletionStart
      for (const content of hunk.hunkContent) {
        if (content.type === "context") {
          addition += content.lines
          deletion += content.lines
          continue
        }
        return content.deletions > 0 ? `d${deletion}` : `a${addition}`
      }
      return `a${hunk.additionStart}`
    })
    .join(" ")
}

function useMediaQuery(query: string, serverValue = true) {
  return React.useSyncExternalStore(
    (onChange) => {
      const media = window.matchMedia(query)
      media.addEventListener("change", onChange)
      return () => media.removeEventListener("change", onChange)
    },
    () => window.matchMedia(query).matches,
    () => serverValue
  )
}

/* The latest callback behind a stable identity, so Pierre's options object stays the same. */
function useLatest<T>(value: T) {
  const ref = React.useRef(value)
  React.useLayoutEffect(() => {
    ref.current = value
  })
  return ref
}

/* ---------------------------------------------------------------------------------------------
 * Height glide
 * ------------------------------------------------------------------------------------------- */

/*
 * Glides a file between its full height and its header, like Collapsible's panel. Pierre owns the
 * body inside a shadow root, so this animates the file's outer box instead: collapsing folds it
 * to the header and then drops the body; expanding holds it at the header, mounts the body, and
 * glides open once the body has a height. An interrupted glide reverses from where it is.
 */
function useHeightGlide(
  outerRef: React.RefObject<HTMLElement | null>,
  innerRef: React.RefObject<HTMLElement | null>
) {
  const animationRef = React.useRef<Animation | null>(null)
  const cleanupRef = React.useRef<(() => void) | null>(null)

  const stop = React.useCallback(() => {
    cleanupRef.current?.()
    cleanupRef.current = null
    const height = outerRef.current?.getBoundingClientRect().height
    animationRef.current?.cancel()
    animationRef.current = null
    return height
  }, [outerRef])

  React.useEffect(
    () => () => {
      stop()
    },
    [stop]
  )

  const hold = React.useCallback(
    (height: number) => {
      const outer = outerRef.current
      if (!outer) return
      animationRef.current = outer.animate([{ height: `${height}px` }, { height: `${height}px` }], {
        duration: 1,
        fill: "forwards",
      })
    },
    [outerRef]
  )

  /* The file's borders: what its height adds to the inner box, even while a glide holds it. */
  const chromeHeight = React.useCallback(() => {
    const outer = outerRef.current
    return outer ? outer.offsetHeight - outer.clientHeight : 0
  }, [outerRef])

  /*
   * Waits for the inner box to change from the height it has now, then calls `onSettle` with its
   * outer height. ResizeObserver reports the starting size once, which must not count as the change.
   */
  const whenResized = React.useCallback(
    (onSettle: (to: number) => void) => {
      const inner = innerRef.current
      if (!inner) return
      const chrome = chromeHeight()
      const start = inner.getBoundingClientRect().height
      let done = false
      const finish = () => {
        if (done) return
        done = true
        observer.disconnect()
        window.clearTimeout(timeout)
        cleanupRef.current = null
        onSettle(chrome + inner.getBoundingClientRect().height)
      }
      const observer = new ResizeObserver(() => {
        if (Math.abs(inner.getBoundingClientRect().height - start) > 1) finish()
      })
      observer.observe(inner)
      // A body that never changes height (or renders late) snaps rather than holding forever.
      const timeout = window.setTimeout(finish, 600)
      cleanupRef.current = () => {
        done = true
        observer.disconnect()
        window.clearTimeout(timeout)
      }
    },
    [innerRef, chromeHeight]
  )

  const play = React.useCallback(
    (from: number, to: number, duration: number, onFinish?: () => void) => {
      const outer = outerRef.current
      animationRef.current?.cancel()
      animationRef.current = null
      if (!outer || Math.abs(from - to) < 1) {
        onFinish?.()
        return
      }
      const animation = outer.animate([{ height: `${from}px` }, { height: `${to}px` }], {
        duration,
        easing: EASE_OUT,
        fill: onFinish ? "forwards" : "none",
      })
      animationRef.current = animation
      animation.onfinish = () => onFinish?.()
    },
    [outerRef]
  )

  /* Folds to the header, then calls `onFolded` to drop the body. The fold holds until it's gone. */
  const collapse = React.useCallback(
    (onFolded: () => void) => {
      const outer = outerRef.current
      const inner = innerRef.current
      const header = inner?.querySelector<HTMLElement>('[data-slot="diff-file-header"]')
      const from = stop() ?? outer?.offsetHeight ?? 0
      if (!outer || !inner || !header || prefersReducedMotion()) {
        onFolded()
        return
      }
      const to = chromeHeight() + header.offsetHeight
      play(from, to, durationMs("base"), () => {
        whenResized(() => stop())
        onFolded()
      })
    },
    [outerRef, innerRef, stop, play, whenResized, chromeHeight]
  )

  /*
   * Holds the current height while `reveal` mounts more content, then glides to fit it. A fold
   * reversed before it dropped the body glides straight back to the body's height.
   */
  const expand = React.useCallback(
    (reveal: () => void) => {
      const outer = outerRef.current
      const from = stop() ?? outer?.offsetHeight ?? 0
      if (!outer || prefersReducedMotion()) {
        reveal()
        return
      }
      const natural = outer.offsetHeight
      if (natural - from > 1) {
        reveal()
        play(from, natural, durationMs("slow"))
        return
      }
      hold(from)
      whenResized((to) => play(from, to, durationMs("slow")))
      reveal()
    },
    [outerRef, stop, hold, whenResized, play]
  )

  return { collapse, expand }
}

/* ---------------------------------------------------------------------------------------------
 * DiffFile
 * ------------------------------------------------------------------------------------------- */

type DiffFileProps<T> = Omit<React.ComponentProps<"section">, "children"> & {
  file: DiffFileData
  layout?: DiffLayout
  lineDiffType?: DiffLineDiffType
  wrap?: boolean
  annotations?: readonly DiffAnnotation<T>[]
  renderAnnotation?: (annotation: DiffAnnotation<T>, file: DiffFileData) => React.ReactNode
  /** The selected line range. A selection in another file is ignored. */
  selection?: DiffSelection | null
  onSelectionChange?: (selection: DiffSelection | null) => void
  viewed?: boolean
  onViewedChange?: (viewed: boolean) => void
  collapsed?: boolean
  defaultCollapsed?: boolean
  onCollapsedChange?: (collapsed: boolean) => void
  /** Above this many changed lines the file shows a "Load diff" button instead of rendering. */
  largeDiffLines?: number
  onTokenEnter?: TokenHandler
  onTokenLeave?: TokenHandler
  /** Height of anything fixed above the page's scroll, such as an app bar. File headers stick below it. */
  stickyTop?: number | string
}

/**
 * One reviewable file, rendered by @pierre/diffs with Dogwoman's tokens and Shiki theme. Marking
 * it viewed folds it to its header with Collapsible's glide; unmarking opens it again. Binary
 * files show a one-line placeholder, and files above `largeDiffLines` wait behind "Load diff".
 */
function DiffFile<T = unknown>({
  file,
  layout = "stacked",
  lineDiffType = "word-alt",
  wrap = false,
  annotations,
  renderAnnotation,
  selection,
  onSelectionChange,
  viewed,
  onViewedChange,
  collapsed: collapsedProp,
  defaultCollapsed = false,
  onCollapsedChange,
  largeDiffLines = 2000,
  onTokenEnter,
  onTokenLeave,
  stickyTop,
  className,
  style,
  onKeyDown,
  ...props
}: DiffFileProps<T>) {
  const outerRef = React.useRef<HTMLElement>(null)
  const innerRef = React.useRef<HTMLDivElement>(null)
  const glide = useHeightGlide(outerRef, innerRef)

  const diff = React.useMemo(
    () => parseFile(file),
    // Only the inputs that change the parse; a new `meta` node shouldn't re-parse the patch.
    [file.status, file.patch, file.oldContents, file.newContents, file.path, file.oldPath]
  )
  const { additions, deletions } = React.useMemo(() => countChanges(diff), [diff])
  const targets = React.useMemo(() => hunkTargets(diff), [diff])
  // On a cold page Pierre can leave a diff empty if it mounts before its highlighter loads, so the
  // file shows just its header for that first moment.
  const highlighterReady = useHighlighterReady(file.path)
  // Split diffs wait for a wide window, as in the wireframes.
  const wide = useMediaQuery(WIDE_QUERY)
  const effectiveLayout = wide ? layout : "stacked"

  // A file that arrives already viewed starts folded, as if it had just been marked.
  const [uncontrolledCollapsed, setUncontrolledCollapsed] = React.useState(defaultCollapsed || viewed === true)
  const collapsed = collapsedProp ?? uncontrolledCollapsed
  // What is rendered. It trails `collapsed` while the file folds, so the body stays visible.
  const [bodyHidden, setBodyHidden] = React.useState(collapsed)
  const [loaded, setLoaded] = React.useState(false)
  const [loading, setLoading] = React.useState(false)
  const gated = diff != null && additions + deletions > largeDiffLines && !loaded

  const previousCollapsed = React.useRef(collapsed)
  React.useLayoutEffect(() => {
    if (previousCollapsed.current === collapsed) return
    previousCollapsed.current = collapsed
    if (collapsed) glide.collapse(() => setBodyHidden(true))
    else glide.expand(() => setBodyHidden(false))
  }, [collapsed, glide])

  const setCollapsed = (next: boolean) => {
    onCollapsedChange?.(next)
    if (collapsedProp === undefined) setUncontrolledCollapsed(next)
  }

  // Viewed is controlled: the file folds when the parent accepts the change, not when it's asked.
  const previousViewed = React.useRef(viewed)
  React.useEffect(() => {
    if (previousViewed.current === viewed) return
    previousViewed.current = viewed
    if (viewed !== undefined && viewed !== collapsed) setCollapsed(viewed)
    // Only a change in `viewed` should fold or open the file.
  }, [viewed])

  // Rendering thousands of lines blocks the page for a moment, so the spinner paints first. The
  // button then disappears, so focus moves to the file's header instead of falling to the page.
  const refocusAfterLoad = React.useRef(false)
  const loadDiff = (event: React.MouseEvent<HTMLButtonElement>) => {
    refocusAfterLoad.current = event.currentTarget === document.activeElement
    setLoading(true)
    requestAnimationFrame(() => setTimeout(() => glide.expand(() => setLoaded(true))))
  }
  React.useEffect(() => {
    if (!loaded || !refocusAfterLoad.current) return
    refocusAfterLoad.current = false
    outerRef.current?.querySelector<HTMLElement>('[data-slot="diff-file-toggle"]')?.focus({ preventScroll: true })
  }, [loaded])

  const conflictView = useConflictView({ file: file.conflict ?? null, changeId: file.changeId })

  const header = (
    <DiffFileHeader
      status={conflictView ? "conflict" : file.status}
      path={file.path}
      oldPath={file.oldPath}
      additions={diff && !conflictView ? additions : undefined}
      deletions={diff && !conflictView ? deletions : undefined}
      viewed={viewed}
      onViewedChange={onViewedChange}
      collapsed={collapsed}
      onCollapsedChange={setCollapsed}
      meta={
        conflictView ? (
          <>
            {file.meta}
            {conflictView.meta}
          </>
        ) : (
          file.meta
        )
      }
      actions={conflictView?.actions}
    />
  )

  const latest = useLatest({ onSelectionChange, onTokenEnter, onTokenLeave, path: file.path })
  const options = React.useMemo<PierreOptions>(
    () => ({
      theme: DOGWOMAN_SHIKI_THEME_NAME,
      themeType: "light",
      diffStyle: effectiveLayout === "split" ? "split" : "unified",
      lineDiffType,
      overflow: wrap ? "wrap" : "scroll",
      hunkSeparators: "line-info",
      diffIndicators: "bars",
      stickyHeader: true,
      collapsed: bodyHidden,
      unsafeCSS: DIFF_CSS,
      enableLineSelection: true,
      onLineSelected: (range) => latest.current.onSelectionChange?.(toSelection(latest.current.path, range)),
      onTokenEnter: (token, event) => latest.current.onTokenEnter?.(token, event),
      onTokenLeave: (token, event) => latest.current.onTokenLeave?.(token, event),
      onPostRender: (node) => {
        setLoading(false)
        enhanceExpandButtons(node.shadowRoot ?? node)
      },
    }),
    [effectiveLayout, lineDiffType, wrap, bodyHidden, latest]
  )

  const lineAnnotations = React.useMemo<DiffLineAnnotation<DiffAnnotation<unknown>>[] | undefined>(
    () =>
      annotations?.map((annotation) => ({
        side: annotation.side,
        lineNumber: annotation.lineNumber,
        metadata: annotation as DiffAnnotation<unknown>,
      })),
    [annotations]
  )

  /* Annotations added after the file first renders rise in, like a new message in a thread. */
  const seenAnnotations = React.useRef<Set<string> | null>(null)
  React.useEffect(() => {
    seenAnnotations.current = new Set(annotations?.map((annotation) => annotation.id))
  }, [annotations])

  const selectedLines = React.useMemo<SelectedLineRange | null | undefined>(() => {
    if (selection === undefined) return undefined
    if (selection === null || selection.path !== file.path) return null
    return { start: selection.startLine, end: selection.endLine, side: selection.side, endSide: selection.side }
  }, [selection, file.path])

  let body: React.ReactNode = null
  if (!bodyHidden) {
    if (conflictView) {
      body = conflictView.body
    } else if (file.status === "binary") {
      body = <DiffFilePlaceholder>Binary file not shown.</DiffFilePlaceholder>
    } else if (diff == null) {
      body = <DiffFilePlaceholder>No changes to show.</DiffFilePlaceholder>
    } else if (gated) {
      body = (
        <DiffFilePlaceholder>
          <span>
            Large diff: {(additions + deletions).toLocaleString()} changed lines are hidden to keep the page quick.
          </span>
          <Button variant="secondary" size="sm" status={loading ? "loading" : "idle"} onClick={loadDiff}>
            Load diff
          </Button>
        </DiffFilePlaceholder>
      )
    }
  }

  const usePierre = !conflictView && diff != null && !gated && highlighterReady

  return (
    <section
      ref={outerRef}
      data-slot="diff-file"
      data-path={file.path}
      data-status={conflictView ? "conflict" : file.status}
      data-collapsed={collapsed || undefined}
      data-hunks={usePierre && !bodyHidden ? targets : undefined}
      // A group, not a region: a long change would otherwise fill the landmark list.
      role="group"
      aria-label={file.path}
      className={cn("scroll-mt-[calc(var(--diff-sticky-top,0px)+0.75rem)] overflow-clip rounded-md border bg-card", className)}
      style={
        stickyTop === undefined
          ? style
          : ({ "--diff-sticky-top": typeof stickyTop === "number" ? `${stickyTop}px` : stickyTop, ...style } as React.CSSProperties)
      }
      onKeyDown={(event) => {
        onKeyDown?.(event)
        conflictView?.onKeyDown(event)
      }}
      {...props}
    >
      <div ref={innerRef} data-slot="diff-file-inner">
        {usePierre ? (
          <PierreFileDiff<DiffAnnotation<unknown>>
            fileDiff={diff}
            options={options}
            lineAnnotations={lineAnnotations}
            selectedLines={selectedLines}
            className="block"
            style={DIFF_VARIABLES}
            renderCustomHeader={() => header}
            renderAnnotation={
              renderAnnotation
                ? ({ metadata }) => {
                    const annotation = metadata as DiffAnnotation<T>
                    const entering = seenAnnotations.current != null && !seenAnnotations.current.has(annotation.id)
                    return (
                      // Pierre keys its annotation wrappers by position; the id key keeps a thread's
                      // state from passing to another thread when annotations are added or removed.
                      <div
                        key={annotation.id}
                        data-slot="diff-annotation"
                        data-annotation-id={annotation.id}
                        className={cn(
                          "font-sans text-body text-foreground",
                          entering && "motion-safe:animate-[dogwoman-rise-in_var(--duration-slow)_var(--ease-out)_both]"
                        )}
                      >
                        {renderAnnotation(annotation, file)}
                      </div>
                    )
                  }
                : undefined
            }
          />
        ) : (
          <>
            <div className="sticky top-(--diff-sticky-top,0px) z-[1]">{header}</div>
            {body}
          </>
        )}
      </div>
    </section>
  )
}

/*
 * Old and new line numbers count different files, so a range dragged across both sides can't be
 * one range. It shrinks to the line where the drag started.
 */
function toSelection(path: string, range: SelectedLineRange | null): DiffSelection | null {
  if (!range) return null
  const side = range.side ?? range.endSide ?? "additions"
  const sameSide = (range.endSide ?? side) === side
  return {
    path,
    side,
    startLine: sameSide ? Math.min(range.start, range.end) : range.start,
    endLine: sameSide ? Math.max(range.start, range.end) : range.start,
  }
}

function DiffFilePlaceholder({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="diff-file-placeholder"
      className={cn(
        "flex flex-wrap items-center justify-between gap-x-4 gap-y-2 border-t bg-diff-gutter px-4 py-2.5 text-label text-muted-foreground",
        className
      )}
      {...props}
    />
  )
}

/* ---------------------------------------------------------------------------------------------
 * DiffView
 * ------------------------------------------------------------------------------------------- */

type DiffViewProps<T> = Omit<React.ComponentProps<"div">, "children"> & {
  files: readonly DiffFileData[]
  /** `split` needs a window at least 1024px wide; narrower windows stack. */
  layout?: DiffLayout
  lineDiffType?: DiffLineDiffType
  wrap?: boolean
  /** Annotations keyed by file path. */
  annotations?: Readonly<Record<string, readonly DiffAnnotation<T>[]>>
  renderAnnotation?: (annotation: DiffAnnotation<T>, file: DiffFileData) => React.ReactNode
  selection?: DiffSelection | null
  onSelectionChange?: (selection: DiffSelection | null) => void
  /** Paths marked viewed. */
  viewed?: readonly string[]
  onViewedChange?: (path: string, viewed: boolean) => void
  /** Paths collapsed. Leave undefined to let each file hold its own state. */
  collapsed?: readonly string[]
  onCollapsedChange?: (path: string, collapsed: boolean) => void
  /** Files that start collapsed when `collapsed` isn't given, such as generated lockfiles. */
  defaultCollapsed?: (file: DiffFileData) => boolean
  largeDiffLines?: number
  onTokenEnter?: TokenHandler
  onTokenLeave?: TokenHandler
  stickyTop?: number | string
}

function isEditable(target: EventTarget | undefined) {
  if (!(target instanceof HTMLElement)) return false
  return target.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName)
}

/* Tints a line and its gutter cell with Snippet's copy flash, so a jump shows where it landed. */
function flashLine(line: HTMLElement) {
  const index = line.getAttribute("data-line-index")
  const root = line.getRootNode() as ShadowRoot | Document
  flashElements(index ? root.querySelectorAll<HTMLElement>(`[data-line-index="${index}"]`) : [line])
}

/**
 * A list of reviewable files. With focus anywhere inside, n / p jump between files and ] / [
 * between hunks; each jump scrolls, moves focus to the file's header, flashes the landing line
 * and is announced. Everything else passes through to `DiffFile`.
 */
function DiffView<T = unknown>({
  files,
  layout = "stacked",
  lineDiffType,
  wrap,
  annotations,
  renderAnnotation,
  selection,
  onSelectionChange,
  viewed,
  onViewedChange,
  collapsed,
  onCollapsedChange,
  defaultCollapsed,
  largeDiffLines,
  onTokenEnter,
  onTokenLeave,
  stickyTop,
  className,
  onKeyDown,
  "aria-label": ariaLabel = "Changes",
  ...props
}: DiffViewProps<T>) {
  const rootRef = React.useRef<HTMLDivElement>(null)
  const wide = useMediaQuery(WIDE_QUERY)
  const effectiveLayout = wide ? layout : "stacked"
  const [announcement, setAnnouncement] = React.useState("")
  const lastJump = React.useRef<Element | null>(null)

  const viewedSet = React.useMemo(() => (viewed ? new Set(viewed) : null), [viewed])
  const collapsedSet = React.useMemo(() => (collapsed ? new Set(collapsed) : null), [collapsed])

  function jump(kind: "file" | "hunk", direction: 1 | -1) {
    const root = rootRef.current
    if (!root) return
    const sections = [...root.querySelectorAll<HTMLElement>('[data-slot="diff-file"]')]
    const targets: { element: HTMLElement; section: HTMLElement; label: string }[] = []
    if (kind === "file") {
      sections.forEach((section, index) =>
        targets.push({ element: section, section, label: `File ${index + 1} of ${sections.length}: ${section.dataset.path}` })
      )
    } else {
      for (const section of sections) {
        const shadow = section.querySelector("diffs-container")?.shadowRoot
        if (!shadow || !section.dataset.hunks) continue
        for (const target of section.dataset.hunks.split(" ")) {
          const type = target[0] === "d" ? "change-deletion" : "change-addition"
          const line = shadow.querySelector<HTMLElement>(`[data-line-type="${type}"][data-line="${target.slice(1)}"]`)
          if (line) targets.push({ element: line, section, label: "" })
        }
      }
      targets.forEach((target, index) => {
        target.label = `Change ${index + 1} of ${targets.length} in ${target.section.dataset.path}`
      })
    }
    if (targets.length === 0) return

    // Step from the last jump while it's still on screen (a smooth scroll may be under way, or
    // the page may not scroll far enough to centre it). Files otherwise step from the file holding
    // focus, and anything else steps from the viewport.
    let index: number
    const lastIndex = targets.findIndex((target) => target.element === lastJump.current)
    const lastRect = lastIndex >= 0 ? targets[lastIndex].element.getBoundingClientRect() : null
    const focusedIndex =
      kind === "file" ? targets.findIndex((target) => target.section.contains(document.activeElement)) : -1
    if (lastRect && lastRect.bottom > 0 && lastRect.top < window.innerHeight) {
      index = lastIndex + direction
    } else if (focusedIndex >= 0) {
      index = focusedIndex + direction
    } else {
      // Files land at their scroll margin, below any sticky app bar; changes land mid-screen.
      const anchor =
        kind === "file" ? parseFloat(getComputedStyle(targets[0].section).scrollMarginTop) || 0 : window.innerHeight / 2
      const position = (element: HTMLElement) => {
        const rect = element.getBoundingClientRect()
        return kind === "file" ? rect.top : rect.top + rect.height / 2
      }
      // Targets are in document order, so the ones above the anchor are a prefix.
      index =
        direction === 1
          ? targets.findIndex((target) => position(target.element) > anchor + 2)
          : targets.filter((target) => position(target.element) < anchor - 2).length - 1
    }
    const target = targets[index]
    if (!target) return

    const behavior = prefersReducedMotion() ? "instant" : "smooth"
    target.element.scrollIntoView({ block: kind === "file" ? "start" : "center", behavior })
    target.section.querySelector<HTMLElement>('[data-slot="diff-file-toggle"]')?.focus({ preventScroll: true })
    if (kind === "hunk") flashLine(target.element)
    else flashElements(target.section.querySelectorAll<HTMLElement>('[data-slot="diff-file-header"]'))
    lastJump.current = target.element
    setAnnouncement(target.label)
  }

  function handleKeyDown(event: React.KeyboardEvent<HTMLDivElement>) {
    onKeyDown?.(event)
    if (event.defaultPrevented || event.metaKey || event.ctrlKey || event.altKey) return
    if (isEditable(event.nativeEvent.composedPath()[0])) return
    const moves: Record<string, ["file" | "hunk", 1 | -1]> = {
      n: ["file", 1],
      p: ["file", -1],
      "]": ["hunk", 1],
      "[": ["hunk", -1],
    }
    const move = moves[event.key]
    if (!move) return
    event.preventDefault()
    jump(...move)
  }

  return (
    <div
      ref={rootRef}
      data-slot="diff-view"
      data-layout={effectiveLayout}
      role="region"
      aria-label={ariaLabel}
      aria-keyshortcuts="n p ] ["
      tabIndex={-1}
      className={cn("flex min-w-0 flex-col gap-3 outline-none", className)}
      onKeyDown={handleKeyDown}
      {...props}
    >
      {files.map((file) => (
        <DiffFile<T>
          key={file.path}
          file={file}
          layout={effectiveLayout}
          lineDiffType={lineDiffType}
          wrap={wrap}
          annotations={annotations?.[file.path]}
          renderAnnotation={renderAnnotation}
          selection={selection}
          onSelectionChange={onSelectionChange}
          viewed={viewedSet ? viewedSet.has(file.path) : onViewedChange ? false : undefined}
          onViewedChange={onViewedChange ? (next) => onViewedChange(file.path, next) : undefined}
          collapsed={collapsedSet ? collapsedSet.has(file.path) : undefined}
          defaultCollapsed={defaultCollapsed?.(file) ?? false}
          onCollapsedChange={onCollapsedChange ? (next) => onCollapsedChange(file.path, next) : undefined}
          largeDiffLines={largeDiffLines}
          onTokenEnter={onTokenEnter}
          onTokenLeave={onTokenLeave}
          stickyTop={stickyTop}
        />
      ))}
      <div aria-live="polite" className="sr-only">
        {announcement}
      </div>
    </div>
  )
}

export {
  DiffView,
  DiffFile,
  DiffFileHeader,
  type DiffAnnotation,
  type DiffFileData,
  type DiffFileProps,
  type DiffFileStatus,
  type DiffLayout,
  type DiffLineDiffType,
  type DiffSelection,
  type DiffSide,
  type DiffViewProps,
}
export type { DiffFileHeaderProps, DiffFileHeaderStatus } from "@/components/ui/diff-file-header"
