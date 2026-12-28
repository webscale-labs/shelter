"use client"

import * as React from "react"
import ArrowDown01Icon from "@hugeicons/core-free-icons/ArrowDown01Icon"
import ArrowUp01Icon from "@hugeicons/core-free-icons/ArrowUp01Icon"
import { HugeiconsIcon } from "@hugeicons/react"
import { parseDiffFromFile } from "@pierre/diffs"
import {
  File as PierreFile,
  FileDiff as PierreFileDiff,
  type FileDiffOptions,
  type FileOptions,
} from "@pierre/diffs/react"

import { SingleToggleGroup } from "@/components/ui/single-toggle-group"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { ChangeId } from "@/components/ui/change-id"
import { Collapsible, CollapsibleChevron, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import { DiffFileHeader } from "@/components/ui/diff-file-header"
import { Kbd } from "@/components/ui/kbd"
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip"
import {
  DIFF_CSS,
  DIFF_VARIABLES,
  DOGWOMAN_SHIKI_THEME_NAME,
  enhanceExpandButtons,
  flashElements,
  useHighlighterReady,
} from "@/lib/diffs"
import { plural, shortId } from "@/lib/format"
import { cn, isEditableTarget, prefersReducedMotion } from "@/lib/utils"

/**
 * One term of a jj conflict: a side (a version that wants to land) or a base (the version
 * a side started from). `label` is jj's own marker text for the term, without the
 * `diff from:` / `to:` framing, e.g. `zsuskuln 3fcbaef9 "Greet by name" (rebase destination)`.
 * When that text names a commit, `changeId`, `commitId` (both as short as jj printed them)
 * and the first line of the `description` are read out of it.
 *
 * `lines` are the term's lines without terminators. A term that ends with a newline does not
 * get a trailing `""`, and an empty term has no lines at all. A carriage return before the
 * newline stays at the end of its line.
 */
export type Term = {
  label: string
  changeId?: string
  commitId?: string
  description?: string
  lines: string[]
}

/**
 * A stretch of a conflicted file. Resolved regions hold text every side agrees on. Conflict
 * regions keep jj's alternating terms as they are: n + 1 `sides` and n `bases`, so
 * `sides.length === bases.length + 1`.
 */
export type Region =
  | { kind: "resolved"; lines: string[] }
  | { kind: "conflict"; sides: Term[]; bases: Term[] }

/**
 * A conflicted file. `fileConflict` names a conflict about the file itself rather than its
 * lines; `regions` holds the content, which is empty when there is none to show.
 */
export type ConflictFile = {
  path: string
  fileConflict?: "content" | "modify-delete" | "add-add" | "binary" | "executable" | "type"
  regions: Region[]
}

type ConflictRegion = Extract<Region, { kind: "conflict" }>

type ConflictMode = "diff" | "sides"

const CONFLICT_MODES = [
  ["diff", "Diff"],
  ["sides", "Sides"],
] as const satisfies readonly (readonly [ConflictMode, string])[]

/** Resolved lines kept visible on each side of a conflict. */
const CONTEXT_LINES = 3

const KIND_LABEL: Record<NonNullable<ConflictFile["fileConflict"]>, string> = {
  content: "content conflict",
  "modify-delete": "modified and deleted",
  "add-add": "added on both sides",
  binary: "binary conflict",
  executable: "executable bit",
  type: "file type",
}

/* Kinds with nothing line-shaped to show: each term gets one line explaining what it did. */
const SUMMARY_KINDS: Partial<Record<NonNullable<ConflictFile["fileConflict"]>, true>> = {
  "modify-delete": true,
  binary: true,
  executable: true,
  type: true,
}

/* Side rails follow the chart palette's plum and persimmon order; bases get a dashed neutral rail. */
const SIDE_RAILS = ["border-chart-1", "border-chart-2", "border-chart-3", "border-chart-4"]

/* The gutter keeps its change bars, tightened for short slices of code. */
const CONFLICT_CSS = `${DIFF_CSS}
  pre { --diffs-gap-block: 4px; }
`

/*
 * Conflict sections are slices of several files, so their line numbers would only count from the
 * top of each slice. They're left out.
 */
const SNAPSHOT_OPTIONS = {
  theme: DOGWOMAN_SHIKI_THEME_NAME,
  themeType: "light",
  disableFileHeader: true,
  disableLineNumbers: true,
  overflow: "scroll",
  unsafeCSS: CONFLICT_CSS,
} satisfies FileOptions<undefined, undefined>

const DIFF_OPTIONS = {
  ...SNAPSHOT_OPTIONS,
  diffStyle: "unified",
  lineDiffType: "word-alt",
  diffIndicators: "bars",
  hunkSeparators: "line-info",
  expandUnchanged: true,
  onPostRender: (node: HTMLElement) => enhanceExpandButtons(node.shadowRoot ?? node),
} satisfies FileDiffOptions<undefined, undefined>

function toContents(lines: string[]) {
  return lines.length === 0 ? "" : `${lines.join("\n")}\n`
}

function TermLabel({ term, title, detail }: { term: Term; title: string; detail?: string }) {
  return (
    <div data-slot="conflict-term-label" className="flex min-w-0 items-center gap-2 px-3 py-1.5 text-caption">
      <span className="shrink-0 font-display text-label text-foreground">{title}</span>
      {detail && <span className="shrink-0 text-muted-foreground">{detail}</span>}
      {term.changeId && <ChangeId id={term.changeId} prefixLength={0} className="shrink-0 text-caption" />}
      {term.commitId && (
        <span className="shrink-0 font-mono text-muted-foreground">
          <span className="sr-only">commit </span>
          {shortId(term.commitId)}
        </span>
      )}
      {term.description ? (
        <span title={term.description} className="min-w-0 truncate text-muted-foreground">
          {term.description}
        </span>
      ) : (
        // Labels jj couldn't tie to a commit, such as "side #2", still say where the term came from.
        !term.changeId &&
        term.label && (
          <span title={term.label} className="min-w-0 truncate text-muted-foreground">
            {term.label}
          </span>
        )
      )}
    </div>
  )
}

function EmptyTerm({ children }: { children: React.ReactNode }) {
  return <p className="px-3 pb-2 text-caption text-muted-foreground italic">{children}</p>
}

/* Plain lines in the code font while the highlighter loads, so the section has its height. */
function PlainLines({ lines }: { lines: string[] }) {
  return (
    <pre aria-busy className="overflow-x-auto px-3 font-mono text-[13px]/[20px] text-foreground">
      {lines.join("\n")}
    </pre>
  )
}

function SnapshotCode({ path, lines }: { path: string; lines: string[] }) {
  const ready = useHighlighterReady(path)
  const file = React.useMemo(() => ({ name: path, contents: toContents(lines) }), [path, lines])
  if (!ready) return <PlainLines lines={lines} />
  return <PierreFile file={file} options={SNAPSHOT_OPTIONS} style={DIFF_VARIABLES} className="block" />
}

function DiffCode({ path, from, to }: { path: string; from: string[]; to: string[] }) {
  const ready = useHighlighterReady(path)
  const unchanged = toContents(from) === toContents(to)
  // Sides that have little in common take seconds to compare, and the server would do it for lines
  // that show without their changes anyway: the highlighter is never ready there.
  const diff = React.useMemo(
    () =>
      ready && !unchanged
        ? parseDiffFromFile({ name: path, contents: toContents(from) }, { name: path, contents: toContents(to) })
        : null,
    [path, from, to, ready, unchanged]
  )
  if (unchanged) return <EmptyTerm>No changes from its base.</EmptyTerm>
  if (diff === null) return <PlainLines lines={to} />
  return <PierreFileDiff fileDiff={diff} options={DIFF_OPTIONS} style={DIFF_VARIABLES} className="block" />
}

function TermSection({
  rail,
  label,
  children,
}: {
  rail: string
  label: React.ReactNode
  children: React.ReactNode
}) {
  return (
    <div data-slot="conflict-term" className={cn("border-s-[3px] transition-[var(--theme-color-properties)]", rail)}>
      {label}
      {children}
    </div>
  )
}

function sideRail(index: number) {
  return SIDE_RAILS[index % SIDE_RAILS.length]
}

/* Sides and bases interleaved as jj writes them: side 1, base 1, side 2, …, side n + 1. */
function interleavedTerms(region: ConflictRegion) {
  return region.sides.flatMap((side, index) => {
    const base = region.bases[index]
    const sideTerm = { term: side, isBase: false, index }
    return base ? [sideTerm, { term: base, isBase: true, index }] : [sideTerm]
  })
}

const BASE_RAIL = "border-dashed border-muted-foreground"

function ConflictRegionView({
  path,
  region,
  index,
  total,
  mode,
}: {
  path: string
  region: ConflictRegion
  index: number
  total: number
  mode: ConflictMode
}) {
  const sections =
    mode === "diff"
      ? region.sides.map((side, sideIndex) =>
          sideIndex === 0 ? (
            <TermSection key="side-1" rail={sideRail(0)} label={<TermLabel term={side} title="Side 1" />}>
              {side.lines.length ? <SnapshotCode path={path} lines={side.lines} /> : <EmptyTerm>Side 1 removes these lines.</EmptyTerm>}
            </TermSection>
          ) : (
            <TermSection
              key={`side-${sideIndex + 1}`}
              rail={sideRail(sideIndex)}
              label={<TermLabel term={side} title={`Side ${sideIndex + 1}`} detail={`changes from base ${sideIndex}`} />}
            >
              <DiffCode path={path} from={region.bases[sideIndex - 1]?.lines ?? []} to={side.lines} />
            </TermSection>
          )
        )
      : interleavedTerms(region).map(({ term, isBase, index: termIndex }) => {
          const title = `${isBase ? "Base" : "Side"} ${termIndex + 1}`
          return (
            <TermSection
              key={title}
              rail={isBase ? BASE_RAIL : sideRail(termIndex)}
              label={<TermLabel term={term} title={title} />}
            >
              {term.lines.length ? (
                <SnapshotCode path={path} lines={term.lines} />
              ) : (
                <EmptyTerm>{isBase ? `${title} has no lines here.` : `${title} removes these lines.`}</EmptyTerm>
              )}
            </TermSection>
          )
        })

  const summary = `Conflict ${index + 1} of ${total} · ${region.sides.length} ${plural(region.sides.length, "side")}`

  return (
    <div
      data-slot="conflict-region"
      data-index={index}
      tabIndex={-1}
      aria-label={summary}
      className={cn(
        "mx-2 my-2 scroll-mt-[calc(var(--diff-sticky-top,0px)+4rem)] overflow-clip rounded-md border-2 border-conflict bg-card",
        "focus-ring outline-transparent focus-visible:outline-ring",
        "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out"
      )}
    >
      <div
        data-slot="conflict-region-header"
        className="flex min-h-9 flex-wrap items-center gap-x-3 gap-y-1 bg-conflict/12 px-3 py-1.5 text-caption"
      >
        <span className="font-display text-label text-foreground">Conflict {index + 1}</span>
        <span className="text-muted-foreground">{region.sides.length} {plural(region.sides.length, "side")}</span>
      </div>
      <div
        key={mode}
        data-slot="conflict-region-terms"
        className="flex flex-col gap-px bg-border motion-safe:animate-[dogwoman-fade-in_var(--duration-base)_var(--ease-out)] [&>*]:bg-card"
      >
        {sections}
      </div>
    </div>
  )
}

/* Resolved text, folded to a few lines on each side of the conflicts around it. */
function ResolvedRegionView({
  path,
  lines,
  before,
  after,
}: {
  path: string
  lines: string[]
  before: boolean
  after: boolean
}) {
  const head = before ? lines.slice(0, CONTEXT_LINES) : []
  const tail = after ? lines.slice(Math.max(head.length, lines.length - CONTEXT_LINES)) : []
  const hidden = lines.slice(head.length, lines.length - tail.length)
  if (hidden.length <= 1) return <SnapshotCode path={path} lines={lines} />

  return (
    <div data-slot="conflict-resolved">
      {head.length > 0 && <SnapshotCode path={path} lines={head} />}
      <Collapsible>
        <CollapsibleTrigger
          className={cn(
            "flex w-full items-center gap-2 bg-diff-gutter px-3 py-1 text-start text-caption text-syntax-comment",
            "focus-ring outline-transparent hover:bg-secondary-hover hover:text-foreground focus-visible:outline-ring",
            "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out"
          )}
        >
          <CollapsibleChevron variant="expand" side="start" className="size-3.5 text-current" />
          {hidden.length} {plural(hidden.length, "resolved line")}
        </CollapsibleTrigger>
        <CollapsibleContent keepMounted>
          <SnapshotCode path={path} lines={hidden} />
        </CollapsibleContent>
      </Collapsible>
      {tail.length > 0 && <SnapshotCode path={path} lines={tail} />}
    </div>
  )
}

/* modify/delete, binary, executable-bit and type conflicts: one line per term instead of content. */
function FileLevelSummary({ file }: { file: ConflictFile }) {
  const region = file.regions.find((item): item is ConflictRegion => item.kind === "conflict")
  if (!region) return <EmptyTerm>jj recorded no terms for this conflict.</EmptyTerm>

  const explain = (term: Term, isBase: boolean) => {
    switch (file.fileConflict) {
      case "modify-delete":
        if (isBase) return "The file before either change."
        return term.lines.length === 0 ? "Deletes the file." : "Modifies the file."
      case "binary":
        return isBase ? "The binary file both sides started from." : "Changes the binary contents."
      default:
        // Executable-bit and type conflicts describe each term's state in its single line.
        return term.lines[0] ?? (isBase ? "The state both sides started from." : "Changes the file.")
    }
  }

  const rows = interleavedTerms(region).map(({ term, isBase, index }) => {
    const title = `${isBase ? "Base" : "Side"} ${index + 1}`
    return (
      <TermSection key={title} rail={isBase ? BASE_RAIL : sideRail(index)} label={<TermLabel term={term} title={title} />}>
        <p className={cn("px-3 pb-2 text-label", isBase ? "text-muted-foreground" : "text-foreground")}>
          {explain(term, isBase)}
        </p>
      </TermSection>
    )
  })

  return (
    <div className="mx-2 my-2 flex flex-col gap-px overflow-clip rounded-md border-2 border-conflict bg-border [&>*]:bg-card">
      {rows}
    </div>
  )
}

type ConflictViewParts = {
  meta: React.ReactNode
  actions: React.ReactNode
  body: React.ReactNode
  onKeyDown: (event: React.KeyboardEvent) => void
}

function Command({ children }: { children: React.ReactNode }) {
  return <code className="rounded-sm bg-secondary px-1 font-mono text-foreground">{children}</code>
}

/**
 * State and parts for a conflicted file, shared by `ConflictView` and `DiffFile`. Returns the
 * header's meta and actions, the body, and a keydown handler for n / p; `null` without a file.
 * `changeId` is the conflicted change, which the help line names.
 */
function useConflictView(file: ConflictFile, changeId: string | undefined): ConflictViewParts
function useConflictView(file: ConflictFile | null, changeId: string | undefined): ConflictViewParts | null
function useConflictView(file: ConflictFile | null, changeId: string | undefined): ConflictViewParts | null {
  const [mode, setMode] = React.useState<ConflictMode>("diff")
  const bodyRef = React.useRef<HTMLDivElement>(null)
  const [current, setCurrent] = React.useState(-1)
  const [announcement, setAnnouncement] = React.useState("")
  // A new file starts navigation over, so a stale position can't strand the arrows.
  const [navigatedFile, setNavigatedFile] = React.useState(file)
  if (navigatedFile !== file) {
    setNavigatedFile(file)
    setCurrent(-1)
  }

  if (!file) return null

  const conflicts = file.regions.filter((region): region is ConflictRegion => region.kind === "conflict")
  const sides = Math.max(0, ...conflicts.map((region) => region.sides.length))
  const summaryOnly = file.fileConflict != null && SUMMARY_KINDS[file.fileConflict] === true
  const total = summaryOnly ? 0 : conflicts.length

  /* Steps to a conflict region. Returns false at either end, so n / p can fall through to the list. */
  const step = (direction: 1 | -1) => {
    const next = current + direction
    if (next < 0 || next >= total) return false
    const region = bodyRef.current?.querySelector<HTMLElement>(`[data-slot="conflict-region"][data-index="${next}"]`)
    if (!region) return false
    region.scrollIntoView({ block: "start", behavior: prefersReducedMotion() ? "instant" : "smooth" })
    region.focus({ preventScroll: true })
    flashElements(region.querySelectorAll<HTMLElement>('[data-slot="conflict-region-header"]'))
    setCurrent(next)
    setAnnouncement(`Conflict ${next + 1} of ${total}`)
    return true
  }

  const onKeyDown = (event: React.KeyboardEvent) => {
    if (event.defaultPrevented || event.metaKey || event.ctrlKey || event.altKey) return
    if (isEditableTarget(event.nativeEvent.composedPath()[0])) return
    const direction = event.key === "n" ? 1 : event.key === "p" ? -1 : 0
    if (direction && step(direction)) event.preventDefault()
  }

  const meta = (
    <>
      {file.fileConflict && file.fileConflict !== "content" && (
        <Badge tone="outline" size="sm">
          {KIND_LABEL[file.fileConflict]}
        </Badge>
      )}
      <span className="text-caption text-muted-foreground">
        {`${summaryOnly ? "" : `${total} ${plural(total, "conflict")} · `}${sides} ${plural(sides, "side")}`}
      </span>
    </>
  )

  const actions = (
    <div data-slot="conflict-view-actions" className="flex items-center gap-1">
      {total > 0 && (
        <>
          <Tooltip>
            <TooltipTrigger
              render={
                <Button variant="ghost" size="icon-sm" aria-label="Previous conflict" aria-keyshortcuts="p" disabled={current <= 0} />
              }
              onClick={() => step(-1)}
            >
              <HugeiconsIcon icon={ArrowUp01Icon} strokeWidth={2} />
            </TooltipTrigger>
            <TooltipContent>
              Previous conflict <Kbd>p</Kbd>
            </TooltipContent>
          </Tooltip>
          <Tooltip>
            <TooltipTrigger
              render={
                <Button
                  variant="ghost"
                  size="icon-sm"
                  aria-label="Next conflict"
                  aria-keyshortcuts="n"
                  disabled={current >= total - 1}
                />
              }
              onClick={() => step(1)}
            >
              <HugeiconsIcon icon={ArrowDown01Icon} strokeWidth={2} />
            </TooltipTrigger>
            <TooltipContent>
              Next conflict <Kbd>n</Kbd>
            </TooltipContent>
          </Tooltip>
          <SingleToggleGroup label="Conflict display" size="sm" options={CONFLICT_MODES} value={mode} onValueChange={setMode} />
        </>
      )}
    </div>
  )

  const conflictIndices = file.regions.flatMap((region, index) => (region.kind === "conflict" ? [index] : []))
  const firstConflict = conflictIndices[0] ?? Infinity
  const lastConflict = conflictIndices.at(-1) ?? -1
  let conflictIndex = 0
  const body = (
    <div ref={bodyRef} data-slot="conflict-view-body" data-mode={mode} className="border-t bg-card pb-1">
      {summaryOnly ? (
        <FileLevelSummary file={file} />
      ) : (
        file.regions.map((region, index) => {
          if (region.kind === "resolved") {
            return (
              <ResolvedRegionView
                key={`resolved-${index}`}
                path={file.path}
                lines={region.lines}
                before={index > firstConflict}
                after={index < lastConflict}
              />
            )
          }
          const regionIndex = conflictIndex++
          return (
            <ConflictRegionView
              key={`conflict-${index}`}
              path={file.path}
              region={region}
              index={regionIndex}
              total={total}
              mode={mode}
            />
          )
        })
      )}
      <p data-slot="conflict-view-help" className="px-3 pt-2 pb-1.5 text-caption text-muted-foreground">
        Resolve it locally: run <Command>jj new {changeId ?? "<change>"}</Command>, then{" "}
        <Command>jj resolve {file.path}</Command>, and squash the fix back with <Command>jj squash</Command>.
      </p>
      <div aria-live="polite" className="sr-only">
        {announcement}
      </div>
    </div>
  )

  return { meta, actions, body, onKeyDown }
}

/**
 * A read-only view of a jj conflict with every side shown honestly, N sides included. "diff"
 * mode mirrors jj (the first side whole, then each later side as changes from its base); "sides"
 * stacks every term as a labeled snapshot. Prev / next and n / p step between conflicts, each
 * landing announced and flashed. Resolving happens in jj, so there are no resolution controls.
 * Inside a DiffView, pass the conflict on the file instead and DiffFile renders this as its body.
 */
function ConflictView({ file, changeId }: { file: ConflictFile; changeId: string }) {
  const view = useConflictView(file, changeId)

  return (
    <section
      data-slot="conflict-view"
      role="group"
      aria-label={`${file.path}, conflicted`}
      className="overflow-clip rounded-md border bg-card"
      onKeyDown={view.onKeyDown}
    >
      <div className="sticky top-(--diff-sticky-top,0px) z-[1]">
        <DiffFileHeader status="conflict" path={file.path} meta={view.meta} actions={view.actions} />
      </div>
      {view.body}
    </section>
  )
}

export { ConflictView, useConflictView }
