"use client"

import * as React from "react"
import { Toolbar } from "@base-ui/react/toolbar"
import {
  autocompletion,
  pickedCompletion,
  startCompletion,
  type Completion,
  type CompletionContext,
  type CompletionResult,
  type CompletionSource,
} from "@codemirror/autocomplete"
import { defaultKeymap, history, historyKeymap } from "@codemirror/commands"
import { markdown, markdownLanguage } from "@codemirror/lang-markdown"
import { HighlightStyle, syntaxHighlighting, syntaxTree, type LanguageDescription } from "@codemirror/language"
import {
  Annotation,
  Compartment,
  EditorSelection,
  EditorState,
  Prec,
  RangeSet,
  RangeValue,
  StateEffect,
  StateField,
  Transaction,
  type ChangeSet,
  type ChangeSpec,
  type Extension,
  type Range,
  type SelectionRange,
  type StateCommand,
} from "@codemirror/state"
import {
  Decoration,
  EditorView,
  ViewPlugin,
  WidgetType,
  drawSelection,
  keymap,
  placeholder as placeholderText,
  type Command,
  type DecorationSet,
  type ViewUpdate,
} from "@codemirror/view"
import AtIcon from "@hugeicons/core-free-icons/AtIcon"
import Attachment01Icon from "@hugeicons/core-free-icons/Attachment01Icon"
import CheckListIcon from "@hugeicons/core-free-icons/CheckListIcon"
import CodeIcon from "@hugeicons/core-free-icons/CodeIcon"
import CodeSquareIcon from "@hugeicons/core-free-icons/CodeSquareIcon"
import FileEditIcon from "@hugeicons/core-free-icons/FileEditIcon"
import LeftToRightListBulletIcon from "@hugeicons/core-free-icons/LeftToRightListBulletIcon"
import LeftToRightListNumberIcon from "@hugeicons/core-free-icons/LeftToRightListNumberIcon"
import Link01Icon from "@hugeicons/core-free-icons/Link01Icon"
import QuoteDownIcon from "@hugeicons/core-free-icons/QuoteDownIcon"
import SourceCodeIcon from "@hugeicons/core-free-icons/SourceCodeIcon"
import TextBoldIcon from "@hugeicons/core-free-icons/TextBoldIcon"
import TextItalicIcon from "@hugeicons/core-free-icons/TextItalicIcon"
import ViewIcon from "@hugeicons/core-free-icons/ViewIcon"
import { HugeiconsIcon } from "@hugeicons/react"
import { tags } from "@lezer/highlight"
import { toast } from "sonner"

import { Button } from "@/components/ui/button"
import { Kbd, KbdGroup } from "@/components/ui/kbd"
import { Skeleton, SkeletonBox } from "@/components/ui/skeleton"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { Toggle } from "@/components/ui/toggle"
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group"
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip"
import { TICK_PATH } from "@/components/ui/tick"
import { editorLimits } from "@/lib/markdown"
import { cn, durationMs, EASE_OUT, isApplePlatform, prefersReducedMotion } from "@/lib/utils"
import { useMediaQuery } from "@/lib/use-media-query"

/*
 * A CodeMirror 6 markdown editor. The markdown string is the only state: decorations, the
 * preview, the raw toggle and variant switches never dispatch document changes, so what the
 * user typed is exactly what onChange returns.
 */

type MarkdownEditorVariant = "document" | "comment"

type MarkdownCompletionKind = "user" | "issue" | "change" | "other"

type MarkdownCompletionItem = {
  label: string
  detail?: string
  /* The text that replaces the trigger and query, such as `@nea` or `#128`. */
  insert: string
  kind: MarkdownCompletionKind
}

/**
 * `"@"` and `"#"` match the character and the word after it. A RegExp matches the token that
 * ends at the cursor (a `$` is added when missing) and must start at a word boundary.
 */
type MarkdownCompletionProvider = {
  trigger: "@" | "#" | RegExp
  search: (query: string) => Promise<MarkdownCompletionItem[]>
}

type MarkdownUploadResult = { url: string; alt?: string }

/* jj prints change IDs with the letters k to z. Three letters is enough to start suggesting. */
const changeIdTrigger = /[k-z]{3,32}$/

const SANS = "var(--font-sans, ui-serif, Georgia, serif)"
const MONO = "var(--font-mono, ui-monospace, monospace)"
const DISPLAY = "var(--font-display, ui-serif, Georgia, serif)"
const THEME_COLORS = "var(--theme-color-properties)"

/* Commands. Each works on every selection range and toggles: run twice, get the input back. */

const FORMAT_EVENT = "input.format"

/* @lezer/common owns SyntaxNode but isn't a direct dependency, so the type comes from the tree API. */
type SyntaxNode = ReturnType<ReturnType<typeof syntaxTree>["resolveInner"]>

function directed(range: SelectionRange, from: number, to: number) {
  return range.anchor <= range.head ? EditorSelection.range(from, to) : EditorSelection.range(to, from)
}

/* The innermost `name` node that covers from–to, looking on both sides of `from`. */
function enclosingNode(state: EditorState, from: number, to: number, name: string): SyntaxNode | null {
  const tree = syntaxTree(state)
  for (const side of [1, -1] as const) {
    for (let node: SyntaxNode | null = tree.resolveInner(from, side); node; node = node.parent) {
      if (node.name === name && node.from <= from && node.to >= to) return node
    }
  }
  return null
}

function runAt(state: EditorState, pos: number, direction: -1 | 1, char: string) {
  let run = 0
  while (run < 3) {
    const at = direction < 0 ? pos - run - 1 : pos + run
    if (at < 0 || at >= state.doc.length || state.sliceDoc(at, at + 1) !== char) break
    run++
  }
  return run
}

function runIn(text: string, char: string, fromEnd: boolean) {
  let run = 0
  while (run < 3 && run < text.length && text[fromEnd ? text.length - 1 - run : run] === char) run++
  return run
}

/* A run of 1 or 3 marks emphasis and a run of 2 or 3 marks strong, so `***both***` is both. */
function hasMark(run: number, size: number) {
  return size === 2 ? run >= 2 : run === 1 || run === 3
}

type InlineFormat = { insert: string; chars: string[]; node: string; mark: string }

function toggleInline(format: InlineFormat): StateCommand {
  const size = format.insert.length
  return ({ state, dispatch }) => {
    if (state.readOnly) return false
    const transaction = state.changeByRange((range) => {
      const { from, to } = range
      const text = state.sliceDoc(from, to)
      for (const char of format.chars) {
        // Marks just outside the selection, as left by a previous toggle.
        if (hasMark(runAt(state, from, -1, char), size) && hasMark(runAt(state, to, 1, char), size)) {
          return {
            changes: [
              { from: from - size, to: from },
              { from: to, to: to + size },
            ],
            range: directed(range, from - size, to - size),
          }
        }
        if (to - from > 2 * size && hasMark(runIn(text, char, false), size) && hasMark(runIn(text, char, true), size)) {
          return {
            changes: [
              { from, to: from + size },
              { from: to - size, to },
            ],
            range: directed(range, from, to - 2 * size),
          }
        }
      }
      const node = enclosingNode(state, from, to, format.node)
      const open = node?.firstChild
      const close = node?.lastChild
      if (open && close && open.from !== close.from && open.name === format.mark && close.name === format.mark) {
        const changes = state.changes([
          { from: open.from, to: open.to },
          { from: close.from, to: close.to },
        ])
        return { changes, range: range.map(changes) }
      }
      return {
        changes: [
          { from, insert: format.insert },
          { from: to, insert: format.insert },
        ],
        range: directed(range, from + size, to + size),
      }
    })
    dispatch(state.update(transaction, { scrollIntoView: true, userEvent: FORMAT_EVENT }))
    return true
  }
}

const toggleBold = toggleInline({ insert: "**", chars: ["*", "_"], node: "StrongEmphasis", mark: "EmphasisMark" })
const toggleItalic = toggleInline({ insert: "_", chars: ["_", "*"], node: "Emphasis", mark: "EmphasisMark" })
const toggleInlineCode = toggleInline({ insert: "`", chars: ["`"], node: "InlineCode", mark: "CodeMark" })

const LINK_TAIL = /^\]\((?:[^()\s]|\([^()\s]*\))*(?:\s+"[^"]*")?\)/
const URL_TEXT = /^(?:https?:\/\/|mailto:)\S+$/i

/*
 * Wraps each selection as `[text](url)` and selects `url`, so typing replaces every
 * placeholder at once. A selected URL becomes the target instead. Inside a link, unwraps it.
 */
const toggleLink: StateCommand = ({ state, dispatch }) => {
  if (state.readOnly) return false
  const transaction = state.changeByRange((range) => {
    const { from, to } = range
    const tail = LINK_TAIL.exec(state.sliceDoc(to, state.doc.lineAt(to).to))
    if (tail && state.sliceDoc(from - 1, from) === "[") {
      return {
        changes: [
          { from: from - 1, to: from },
          { from: to, to: to + tail[0].length },
        ],
        range: directed(range, from - 1, to - 1),
      }
    }
    const link = enclosingNode(state, from, to, "Link")
    const marks = link?.getChildren("LinkMark")
    if (link && marks && marks.length >= 2) {
      const changes = state.changes([
        { from: link.from, to: marks[0].to },
        { from: marks[1].from, to: link.to },
      ])
      return { changes, range: range.map(changes) }
    }
    const text = state.sliceDoc(from, to)
    if (URL_TEXT.test(text)) {
      return { changes: { from, to, insert: `[](${text})` }, range: EditorSelection.cursor(from + 1) }
    }
    return {
      changes: [
        { from, insert: "[" },
        { from: to, insert: "](url)" },
      ],
      range: from === to ? EditorSelection.cursor(from + 1) : EditorSelection.range(to + 3, to + 6),
    }
  })
  dispatch(state.update(transaction, { scrollIntoView: true, userEvent: FORMAT_EVENT }))
  return true
}

const FENCE_CLOSE = /^\s{0,3}(`{3,}|~{3,})\s*$/

const toggleCodeBlock: StateCommand = ({ state, dispatch }) => {
  if (state.readOnly) return false
  const transaction = state.changeByRange((range) => {
    const fence = enclosingNode(state, range.from, range.to, "FencedCode")
    if (fence) {
      const open = state.doc.lineAt(fence.from)
      const close = state.doc.lineAt(fence.to)
      const closes = close.number > open.number && FENCE_CLOSE.test(close.text)
      let specs: ChangeSpec[] = [{ from: open.from, to: Math.min(open.to + 1, state.doc.length) }]
      if (closes) {
        specs =
          close.from - 1 <= open.to + 1
            ? [{ from: open.from, to: close.to }]
            : [...specs, { from: close.from - 1, to: close.to }]
      }
      const changes = state.changes(specs)
      return { changes, range: range.map(changes) }
    }
    const first = state.doc.lineAt(range.from)
    let last = state.doc.lineAt(range.to)
    if (last.number > first.number && last.from === range.to) last = state.doc.line(last.number - 1)
    const shift = (pos: number) => pos + (pos > last.to ? 8 : 4)
    return {
      changes: [
        { from: first.from, insert: "```\n" },
        { from: last.to, insert: "\n```" },
      ],
      range: EditorSelection.range(shift(range.anchor), shift(range.head)),
    }
  })
  dispatch(state.update(transaction, { scrollIntoView: true, userEvent: FORMAT_EVENT }))
  return true
}

type LineFormat = "quote" | "bullet" | "ordered" | "task"

const LIST_MARK = /^(\s*)(?:[-*+] \[[ xX]\] |[-*+] |\d{1,9}[.)] )/
const LINE_MARK: Record<LineFormat, RegExp> = {
  quote: /^( {0,3})> ?/,
  bullet: /^(\s*)[-*+] (?!\[[ xX]\] )/,
  ordered: /^(\s*)\d{1,9}[.)] /,
  task: /^(\s*)[-*+] \[[ xX]\] /,
}

/* Every line any selection touches, once each. A selection that ends at a line start leaves that line out. */
function selectedLineNumbers(state: EditorState) {
  const numbers = new Set<number>()
  for (const range of state.selection.ranges) {
    const first = state.doc.lineAt(range.from).number
    let last = state.doc.lineAt(range.to).number
    if (last > first && state.doc.line(last).from === range.to) last--
    for (let number = first; number <= last; number++) numbers.add(number)
  }
  return [...numbers].sort((a, b) => a - b)
}

/* Cursors at a line start move past an inserted marker, so typing continues after it. */
function mapSelectionAfter(selection: EditorSelection, changes: ChangeSet) {
  return EditorSelection.create(
    selection.ranges.map((range) => EditorSelection.range(changes.mapPos(range.anchor, 1), changes.mapPos(range.head, 1))),
    selection.mainIndex
  )
}

function toggleLineFormat(format: LineFormat): StateCommand {
  const pattern = LINE_MARK[format]
  return ({ state, dispatch }) => {
    if (state.readOnly) return false
    const all = selectedLineNumbers(state).map((number) => state.doc.line(number))
    const content = all.filter((line) => line.text.trim() !== "")
    const lines = content.length ? content : all
    const remove = content.length > 0 && content.every((line) => pattern.test(line.text))
    const specs: ChangeSpec[] = []
    let count = 0
    let previous = -1

    for (const line of lines) {
      if (format === "quote") {
        const match = pattern.exec(line.text)
        if (remove && match) specs.push({ from: line.from + match[1].length, to: line.from + match[0].length })
        else if (!match) specs.push({ from: line.from, insert: "> " })
        continue
      }

      // Numbering runs on across blank lines but restarts after a line the selection skipped.
      let contiguous = previous !== -1
      for (let number = previous + 1; contiguous && number < line.number; number++) {
        if (state.doc.line(number).text.trim() !== "") contiguous = false
      }
      count = contiguous ? count + 1 : 1
      previous = line.number

      const existing = LIST_MARK.exec(line.text)
      const indent = existing ? existing[1].length : (/^\s*/.exec(line.text)?.[0].length ?? 0)
      const markEnd = existing ? existing[0].length : indent
      if (remove) {
        specs.push({ from: line.from + indent, to: line.from + markEnd })
        continue
      }
      const mark = format === "bullet" ? "- " : format === "task" ? "- [ ] " : `${count}. `
      if (format !== "ordered" && pattern.test(line.text)) continue
      if (state.sliceDoc(line.from + indent, line.from + markEnd) === mark) continue
      specs.push({ from: line.from + indent, to: line.from + markEnd, insert: mark })
    }

    const changes = state.changes(specs)
    dispatch(
      state.update({
        changes,
        selection: mapSelectionAfter(state.selection, changes),
        scrollIntoView: true,
        userEvent: FORMAT_EVENT,
      })
    )
    return true
  }
}

const toggleQuote = toggleLineFormat("quote")
const toggleBulletList = toggleLineFormat("bullet")
const toggleOrderedList = toggleLineFormat("ordered")
const toggleTaskList = toggleLineFormat("task")

/*
 * Inserts a ```suggestion fence holding `lines` below the line of each cursor, once per line,
 * and puts a cursor at the end of each block.
 */
function insertSuggestion(lines: string[]): StateCommand {
  return ({ state, dispatch }) => {
    if (state.readOnly) return false
    const body = lines.join("\n")
    const open = "```suggestion\n"
    const numbers = [...new Set(state.selection.ranges.map((range) => state.doc.lineAt(range.head).number))]
    const blocks = numbers.map((number) => {
      const line = state.doc.line(number)
      const blank = line.text.trim() === ""
      const lead = blank ? "" : "\n"
      return { from: blank ? line.from : line.to, to: line.to, lead, insert: `${lead}${open}${body}\n\`\`\`` }
    })
    const changes = state.changes(blocks.map(({ from, to, insert }) => ({ from, to, insert })))
    const cursors = blocks.map(({ from, lead }) =>
      EditorSelection.cursor(changes.mapPos(from, -1) + lead.length + open.length + body.length)
    )
    dispatch(
      state.update({
        changes,
        selection: EditorSelection.create(cursors, Math.min(state.selection.mainIndex, cursors.length - 1)),
        scrollIntoView: true,
        userEvent: "input.suggestion",
      })
    )
    return true
  }
}

/* Types `@` at every cursor, with a space before it after a word, and opens the people list. */
const insertMention: Command = (view) => {
  const { state } = view
  if (state.readOnly) return false
  view.dispatch(
    state.update(
      state.changeByRange((range) => {
        const before = state.sliceDoc(range.from - 1, range.from)
        const insert = before && !/[\s([{]/.test(before) ? " @" : "@"
        return { changes: { from: range.from, insert }, range: EditorSelection.cursor(range.to + insert.length) }
      }),
      { scrollIntoView: true, userEvent: "input.type" }
    )
  )
  startCompletion(view)
  return true
}

type FormatName = "bold" | "italic" | "code" | "link" | "quote" | "codeblock" | "bullet" | "ordered" | "task"

/* The formats around the main cursor, for the toolbar's pressed states. */
function activeFormats(state: EditorState): FormatName[] {
  const found = new Set<FormatName>()
  const tree = syntaxTree(state)
  const pos = state.selection.main.head
  for (const side of [-1, 1] as const) {
    let task = false
    for (let node: SyntaxNode | null = tree.resolveInner(pos, side); node; node = node.parent) {
      switch (node.name) {
        case "StrongEmphasis":
          found.add("bold")
          break
        case "Emphasis":
          found.add("italic")
          break
        case "InlineCode":
          found.add("code")
          break
        case "Link":
          found.add("link")
          break
        case "Blockquote":
          found.add("quote")
          break
        case "FencedCode":
          found.add("codeblock")
          break
        case "ListItem":
          if (!found.has("task") && !found.has("bullet") && !found.has("ordered") && node.getChild("Task")) task = true
          break
        case "BulletList":
          if (task) found.add("task")
          else if (!found.has("task") && !found.has("ordered")) found.add("bullet")
          task = false
          break
        case "OrderedList":
          if (!found.has("task") && !found.has("bullet")) found.add("ordered")
          task = false
          break
      }
    }
  }
  return [...found].sort()
}

class ReferenceValue extends RangeValue {
  constructor(readonly kind: MarkdownCompletionKind) {
    super()
  }
  eq(other: RangeValue) {
    return other instanceof ReferenceValue && other.kind === this.kind
  }
}

const addReference = StateEffect.define<{ from: number; to: number; kind: MarkdownCompletionKind }>()

/* A reference stays a chip until an edit touches it. Then the patterns below decide. */
const referencesField = StateField.define<RangeSet<ReferenceValue>>({
  create: () => RangeSet.empty,
  update(set, tr) {
    if (tr.docChanged) {
      tr.changes.iterChangedRanges((fromA, toA) => {
        set = set.update({ filter: (from, to) => to < fromA || from > toA, filterFrom: fromA, filterTo: toA })
      })
      set = set.map(tr.changes)
    }
    for (const effect of tr.effects) {
      if (effect.is(addReference)) {
        set = set.update({ add: [new ReferenceValue(effect.value.kind).range(effect.value.from, effect.value.to)], sort: true })
      }
    }
    return set
  },
})

class UploadValue extends RangeValue {
  constructor(readonly id: number, readonly text: string) {
    super()
  }
  eq(other: RangeValue) {
    return other instanceof UploadValue && other.id === this.id
  }
}

const addUpload = StateEffect.define<{ id: number; from: number; to: number; text: string }>()
const removeUpload = StateEffect.define<number>()

const uploadsField = StateField.define<RangeSet<UploadValue>>({
  create: () => RangeSet.empty,
  update(set, tr) {
    if (tr.docChanged) set = set.map(tr.changes)
    for (const effect of tr.effects) {
      if (effect.is(addUpload)) {
        const { id, from, to, text } = effect.value
        set = set.update({ add: [new UploadValue(id, text).range(from, to)], sort: true })
      } else if (effect.is(removeUpload)) {
        set = set.update({ filter: (_from, _to, value) => value.id !== effect.value })
      }
    }
    return set
  },
})

function findUpload(state: EditorState, id: number) {
  let found: { from: number; to: number; text: string } | null = null
  state.field(uploadsField).between(0, state.doc.length, (from, to, value) => {
    if (value.id !== id) return
    found = { from, to, text: value.text }
    return false
  })
  return found as { from: number; to: number; text: string } | null
}

let uploadSequence = 0

function markdownUrl(url: string) {
  return /[\s()<>]/.test(url) ? `<${url.replace(/[<>]/g, encodeURIComponent)}>` : url
}

/*
 * Inserts `![Uploading name…]()` for each file, then swaps in the uploaded image or, on
 * failure, removes the placeholder and shows a toast. A placeholder the user has since
 * edited or deleted is left alone.
 */
function uploadFiles(
  view: EditorView,
  files: File[],
  onUpload: (file: File) => Promise<MarkdownUploadResult>,
  announce: (message: string) => void,
  at?: number
) {
  for (const [index, file] of files.entries()) {
    const id = ++uploadSequence
    const text = `![Uploading ${file.name}…]()`
    const range = view.state.selection.main
    const from = index === 0 && at !== undefined ? at : range.from
    const to = index === 0 && at === undefined ? range.to : from
    const lead = index > 0 ? "\n" : ""
    view.dispatch({
      changes: { from, to, insert: lead + text },
      selection: EditorSelection.cursor(from + lead.length + text.length),
      effects: addUpload.of({ id, from: from + lead.length, to: from + lead.length + text.length, text }),
      scrollIntoView: true,
      userEvent: "input.paste",
    })
    announce(`Uploading ${file.name}`)

    const settle = (insert: string, userEvent: string) => {
      if (!view.dom.isConnected) return false
      const placeholder = findUpload(view.state, id)
      const effects = removeUpload.of(id)
      if (!placeholder || view.state.sliceDoc(placeholder.from, placeholder.to) !== placeholder.text) {
        view.dispatch({ effects })
        return false
      }
      view.dispatch({ changes: { from: placeholder.from, to: placeholder.to, insert }, effects, userEvent })
      return true
    }

    onUpload(file).then(
      (result) => {
        const alt = (result.alt ?? file.name).replace(/[[\]]/g, "")
        if (settle(`![${alt}](${markdownUrl(result.url)})`, "input.upload")) announce(`Uploaded ${file.name}`)
      },
      () => {
        const message = `Couldn't upload ${file.name}`
        toast.error(message)
        announce(message)
        settle("", "delete.upload")
      }
    )
  }
}

/* The live preview approach follows codemirror-markdown-hybrid (MIT) but works from the lezer syntax tree. */

const CHECK_PATH = `<path d="${TICK_PATH}" pathLength="1"/>`

function toggleTaskAt(view: EditorView, pos: number, checked: boolean) {
  if (view.state.readOnly) return
  const line = view.state.doc.lineAt(pos)
  const index = line.text.indexOf("[", pos - line.from)
  if (index < 0 || !/^\[[ xX]\]$/.test(line.text.slice(index, index + 3))) return
  const at = line.from + index + 1
  view.dispatch({ changes: { from: at, to: at + 1, insert: checked ? "x" : " " }, userEvent: "input.toggle" })
}

/*
 * A real checkbox, named after its task. Tab reaches it from the editor and Space toggles it.
 * Reusing its DOM on toggle keeps focus on it and lets the tick draw like Checkbox's does.
 */
class TaskWidget extends WidgetType {
  constructor(readonly checked: boolean, readonly label: string, readonly disabled: boolean) {
    super()
  }
  eq(other: TaskWidget) {
    return other.checked === this.checked && other.label === this.label && other.disabled === this.disabled
  }
  toDOM(view: EditorView) {
    const box = document.createElement("span")
    box.className = "cm-md-task"
    box.innerHTML = `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${CHECK_PATH}</svg>`
    const input = document.createElement("input")
    input.type = "checkbox"
    // Keeps the caret where it is, so the source stays hidden while the box toggles.
    input.addEventListener("mousedown", (event) => event.preventDefault())
    input.addEventListener("change", () => {
      if (view.state.readOnly) {
        input.checked = !input.checked
        return
      }
      toggleTaskAt(view, view.posAtDOM(box), input.checked)
    })
    box.append(input)
    this.updateDOM(box)
    return box
  }
  updateDOM(dom: HTMLElement) {
    dom.dataset.checked = String(this.checked)
    const input = dom.querySelector("input")
    if (!input) return false
    input.checked = this.checked
    input.disabled = this.disabled
    input.setAttribute("aria-label", this.label || "Task")
    return true
  }
}

class BulletWidget extends WidgetType {
  eq() {
    return true
  }
  toDOM() {
    const bullet = document.createElement("span")
    bullet.className = "cm-md-bullet"
    bullet.textContent = "•"
    return bullet
  }
}

class RuleWidget extends WidgetType {
  eq() {
    return true
  }
  toDOM() {
    const rule = document.createElement("span")
    rule.className = "cm-md-hr"
    rule.setAttribute("role", "separator")
    return rule
  }
}

class ImageWidget extends WidgetType {
  constructor(readonly url: string, readonly alt: string) {
    super()
  }
  eq(other: ImageWidget) {
    return other.url === this.url && other.alt === this.alt
  }
  toDOM() {
    const image = document.createElement("img")
    image.className = "cm-md-image"
    image.src = this.url
    image.alt = this.alt
    image.loading = "lazy"
    image.addEventListener("error", () => image.classList.add("cm-md-image-broken"))
    return image
  }
}

/* A sweep across the pill while the upload runs. Reduced motion hides it. */
class UploadWidget extends WidgetType {
  constructor(readonly label: string) {
    super()
  }
  eq(other: UploadWidget) {
    return other.label === this.label
  }
  toDOM() {
    const pill = document.createElement("span")
    pill.dataset.slot = "markdown-editor-upload"
    pill.className = cn(
      "relative inline-flex max-w-full items-center overflow-hidden rounded-sm bg-secondary px-2 align-middle font-sans text-caption text-muted-foreground",
      "after:absolute after:inset-0 after:animate-shimmer after:bg-[linear-gradient(90deg,transparent,var(--secondary-hover),transparent)]",
      "rtl:after:[animation-direction:reverse] motion-reduce:after:hidden"
    )
    pill.textContent = this.label
    return pill
  }
}

const hidden = Decoration.replace({})
const bullet = Decoration.replace({ widget: new BulletWidget() })
const rule = Decoration.replace({ widget: new RuleWidget() })
const styles = {
  strong: Decoration.mark({ class: "cm-md-strong" }),
  em: Decoration.mark({ class: "cm-md-em" }),
  strike: Decoration.mark({ class: "cm-md-strike" }),
  code: Decoration.mark({ class: "cm-md-code" }),
  link: Decoration.mark({ class: "cm-md-link" }),
  number: Decoration.mark({ class: "cm-md-list-number" }),
  upload: Decoration.mark({ class: "cm-md-uploading text-shimmer" }),
}
const referenceMarks: Record<MarkdownCompletionKind, Decoration> = {
  user: Decoration.mark({ class: "cm-md-ref cm-md-ref-user" }),
  issue: Decoration.mark({ class: "cm-md-ref cm-md-ref-issue" }),
  change: Decoration.mark({ class: "cm-md-ref cm-md-ref-change" }),
  other: Decoration.mark({ class: "cm-md-ref" }),
}

/* References typed by hand. Change IDs need jj's full 8 letters here, so words aren't mistaken for them. */
const REFERENCE_PATTERNS: [MarkdownCompletionKind, RegExp][] = [
  ["user", /(?<![\w@`/])@[A-Za-z0-9](?:[\w.-]*[A-Za-z0-9_])?/g],
  ["issue", /(?<![\w&#`/.-])[\w.-]+\/[\w.-]+#\d+\b|(?<![\w&#`/])#\d+\b/g],
  ["change", /(?<![\w])[k-z]{8,32}(?![\w])/g],
]

const NO_REFERENCES: Record<string, true> = {
  InlineCode: true,
  FencedCode: true,
  CodeBlock: true,
  Link: true,
  Image: true,
  URL: true,
  Autolink: true,
  HTMLBlock: true,
  HTMLTag: true,
  CommentBlock: true,
  Table: true,
}

function insideAny(state: EditorState, pos: number, names: Record<string, true>) {
  for (let node: SyntaxNode | null = syntaxTree(state).resolveInner(pos, 1); node; node = node.parent) {
    if (names[node.name]) return true
  }
  return false
}

function buildPreview(view: EditorView): DecorationSet {
  const { state } = view
  const decorations: Range<Decoration>[] = []
  const lineClasses = new Map<number, Set<string>>()
  const selection = view.hasFocus ? state.selection.ranges : []
  const touches = (from: number, to: number) => selection.some((range) => range.from <= to && range.to >= from)
  const lineTouched = (pos: number) => {
    const line = state.doc.lineAt(pos)
    return touches(line.from, line.to)
  }
  const hide = (from: number, to: number) => {
    if (to > from) decorations.push(hidden.range(from, to))
  }
  const addLines = (from: number, to: number, className: (line: number, first: number, last: number) => string) => {
    const first = state.doc.lineAt(from).number
    const last = state.doc.lineAt(to).number
    for (let number = first; number <= last; number++) {
      const start = state.doc.line(number).from
      const set = lineClasses.get(start) ?? new Set<string>()
      for (const name of className(number, first, last).split(" ")) if (name) set.add(name)
      lineClasses.set(start, set)
    }
  }
  const tree = syntaxTree(state)

  for (const { from, to } of view.visibleRanges) {
    tree.iterate({
      from,
      to,
      enter: (ref) => {
        const node = ref.node
        const parent = node.parent
        switch (ref.name) {
          case "ATXHeading1":
          case "ATXHeading2":
          case "ATXHeading3":
          case "ATXHeading4":
          case "ATXHeading5":
          case "ATXHeading6":
            addLines(ref.from, ref.from, () => `cm-md-heading cm-md-h${ref.name.slice(-1)}`)
            return
          case "SetextHeading1":
          case "SetextHeading2": {
            const underline = node.getChild("HeaderMark")
            const end = underline ? Math.max(ref.from, underline.from - 1) : ref.to
            addLines(ref.from, end, () => `cm-md-heading cm-md-h${ref.name.slice(-1)}`)
            return
          }
          case "HeaderMark":
            if (!parent?.name.startsWith("ATXHeading") || touches(parent.from, parent.to)) return
            if (ref.from === parent.from) hide(ref.from, state.sliceDoc(ref.to, ref.to + 1) === " " ? ref.to + 1 : ref.to)
            else hide(state.sliceDoc(ref.from - 1, ref.from) === " " ? ref.from - 1 : ref.from, ref.to)
            return
          case "StrongEmphasis":
            decorations.push(styles.strong.range(ref.from, ref.to))
            return
          case "Emphasis":
            decorations.push(styles.em.range(ref.from, ref.to))
            return
          case "Strikethrough":
            decorations.push(styles.strike.range(ref.from, ref.to))
            return
          case "InlineCode":
            decorations.push(styles.code.range(ref.from, ref.to))
            return
          case "EmphasisMark":
          case "StrikethroughMark":
            if (parent && !touches(parent.from, parent.to)) hide(ref.from, ref.to)
            return
          case "CodeMark":
            if (parent?.name === "InlineCode" && !touches(parent.from, parent.to)) hide(ref.from, ref.to)
            return
          case "Link": {
            const marks = node.getChildren("LinkMark")
            if (marks.length < 2) return
            if (marks[1].from > marks[0].to) decorations.push(styles.link.range(marks[0].to, marks[1].from))
            if (!touches(ref.from, ref.to)) {
              hide(ref.from, marks[0].to)
              hide(marks[1].from, ref.to)
            }
            return
          }
          case "Autolink": {
            const url = node.getChild("URL")
            if (!url) return false
            decorations.push(styles.link.range(url.from, url.to))
            if (!touches(ref.from, ref.to)) {
              hide(ref.from, url.from)
              hide(url.to, ref.to)
            }
            return false
          }
          case "URL":
            if (parent && (parent.name === "Link" || parent.name === "Image")) return
            decorations.push(styles.link.range(ref.from, ref.to))
            return
          case "Image": {
            const marks = node.getChildren("LinkMark")
            const alt = marks.length >= 2 ? state.sliceDoc(marks[0].to, marks[1].from) : ""
            const url = node.getChild("URL")
            const src = url ? state.sliceDoc(url.from, url.to) : ""
            const uploading = !src && alt.startsWith("Uploading ")
            // A paste leaves the cursor right after its placeholder, which still shows as the pill.
            const revealed = uploading
              ? selection.some((range) => range.from < ref.to && range.to > ref.from)
              : touches(ref.from, ref.to)
            if (state.doc.lineAt(ref.from).number !== state.doc.lineAt(ref.to).number) return
            const widget = uploading ? new UploadWidget(alt) : src ? new ImageWidget(src, alt) : null
            if (!widget) return
            // With its source showing, an image keeps its thumbnail after the source.
            if (!revealed) decorations.push(Decoration.replace({ widget }).range(ref.from, ref.to))
            else if (!uploading) decorations.push(Decoration.widget({ widget, side: 1 }).range(ref.to))
            else return
            return false
          }
          case "Task": {
            const marker = node.getChild("TaskMarker")
            const listMark = node.prevSibling
            if (!marker) return
            const start = listMark?.name === "ListMark" ? listMark.from : marker.from
            if (touches(start, marker.to)) return
            const checked = /x/i.test(state.sliceDoc(marker.from, marker.to))
            const label = state.sliceDoc(marker.to, state.doc.lineAt(marker.to).to).trim()
            decorations.push(
              Decoration.replace({ widget: new TaskWidget(checked, label, state.readOnly) }).range(start, marker.to)
            )
            return
          }
          case "ListMark": {
            if (node.nextSibling?.name === "Task") return
            const list = parent?.parent?.name
            if (list === "OrderedList") decorations.push(styles.number.range(ref.from, ref.to))
            else if (list === "BulletList" && !touches(ref.from, ref.to)) decorations.push(bullet.range(ref.from, ref.to))
            return
          }
          case "Blockquote":
            addLines(ref.from, ref.to, () => "cm-md-quote")
            return
          case "QuoteMark":
            if (!lineTouched(ref.from)) hide(ref.from, state.sliceDoc(ref.to, ref.to + 1) === " " ? ref.to + 1 : ref.to)
            return
          case "HorizontalRule":
            if (!touches(ref.from, ref.to)) decorations.push(rule.range(ref.from, ref.to))
            return false
          case "FencedCode":
            addLines(ref.from, ref.to, (line, first, last) => {
              const fence = state.doc.line(line)
              const marker = (line === first || line === last) && /^\s{0,3}(`{3,}|~{3,})/.test(fence.text)
              return cn(
                "cm-md-fence",
                line === first && "cm-md-fence-start",
                line === last && "cm-md-fence-end",
                marker && "cm-md-fence-marker"
              )
            })
            return false
          case "CodeBlock":
            addLines(ref.from, ref.to, (line, first, last) =>
              cn("cm-md-fence", line === first && "cm-md-fence-start", line === last && "cm-md-fence-end")
            )
            return false
          case "Table":
            addLines(ref.from, ref.to, () => "cm-md-table")
            return false
          case "HTMLBlock":
          case "CommentBlock":
            return false
        }
      },
    })

    // Chips: references inserted from completions keep their kind; typed ones match the patterns.
    const chips = new Set<string>()
    state.field(referencesField).between(from, to, (start, end, value) => {
      chips.add(`${start}:${end}`)
      decorations.push(referenceMarks[value.kind].range(start, end))
    })
    for (let pos = from; pos <= to; ) {
      const line = state.doc.lineAt(pos)
      for (const [kind, pattern] of REFERENCE_PATTERNS) {
        pattern.lastIndex = 0
        for (let match = pattern.exec(line.text); match; match = pattern.exec(line.text)) {
          const start = line.from + match.index
          const end = start + match[0].length
          // A reference still being typed stays plain until the cursor leaves it.
          if (end > to || chips.has(`${start}:${end}`) || touches(start, end) || insideAny(state, start, NO_REFERENCES)) {
            continue
          }
          chips.add(`${start}:${end}`)
          decorations.push(referenceMarks[kind].range(start, end))
        }
      }
      pos = line.to + 1
    }
  }

  for (const [from, names] of lineClasses) {
    decorations.push(Decoration.line({ class: [...names].join(" ") }).range(from))
  }
  return Decoration.set(decorations, true)
}

const livePreview = ViewPlugin.fromClass(
  class {
    decorations: DecorationSet
    constructor(view: EditorView) {
      this.decorations = buildPreview(view)
    }
    update(update: ViewUpdate) {
      if (
        update.docChanged ||
        update.viewportChanged ||
        update.selectionSet ||
        update.focusChanged ||
        update.startState.readOnly !== update.state.readOnly ||
        syntaxTree(update.startState) !== syntaxTree(update.state) ||
        update.startState.field(referencesField) !== update.state.field(referencesField)
      ) {
        this.decorations = buildPreview(update.view)
      }
    }
  },
  { decorations: (plugin) => plugin.decorations }
)

/* Raw mode, and a revealed placeholder in live preview, shimmer the placeholder text itself. */
const uploadShimmer = EditorView.decorations.compute([uploadsField], (state) => {
  const marks: Range<Decoration>[] = []
  state.field(uploadsField).between(0, state.doc.length, (from, to) => {
    if (to > from) marks.push(styles.upload.range(from, to))
  })
  return Decoration.set(marks, true)
})

const highlightStyle = HighlightStyle.define([
  { tag: tags.heading, fontWeight: "600" },
  { tag: tags.strong, fontWeight: "700" },
  { tag: tags.emphasis, fontStyle: "italic" },
  { tag: tags.strikethrough, textDecoration: "line-through" },
  { tag: [tags.link, tags.url], color: "var(--accent)" },
  { tag: tags.quote, color: "var(--muted-foreground)" },
  { tag: [tags.processingInstruction, tags.contentSeparator, tags.labelName], color: "var(--syntax-punctuation)" },
  { tag: tags.keyword, color: "var(--syntax-keyword)" },
  { tag: [tags.string, tags.special(tags.string), tags.regexp, tags.character], color: "var(--syntax-string)" },
  {
    tag: [tags.number, tags.bool, tags.null, tags.atom, tags.constant(tags.name), tags.standard(tags.name)],
    color: "var(--syntax-constant)",
  },
  {
    tag: [tags.function(tags.variableName), tags.function(tags.propertyName), tags.macroName],
    color: "var(--syntax-function)",
  },
  { tag: [tags.typeName, tags.className, tags.namespace, tags.tagName], color: "var(--syntax-type)" },
  { tag: [tags.comment, tags.meta], color: "var(--syntax-comment)", fontStyle: "italic" },
  { tag: [tags.punctuation, tags.operator, tags.bracket, tags.separator], color: "var(--syntax-punctuation)" },
])

const editorTheme = EditorView.theme({
  "&": { color: "var(--foreground)", backgroundColor: "transparent", fontSize: "1rem" },
  "&.cm-focused": { outline: "none" },
  ".cm-scroller": {
    fontFamily: SANS,
    lineHeight: "1.5rem",
    scrollbarWidth: "thin",
    scrollbarColor: "var(--sand-400) transparent",
  },
  ".cm-content": { padding: "0.5rem 0", caretColor: "var(--foreground)" },
  "&[data-variant=document] .cm-content": { minHeight: "12rem" },
  "&[data-variant=comment] .cm-content": { minHeight: "5.5rem" },
  "&[data-variant=comment] .cm-scroller": { maxHeight: "18rem" },
  "&[data-mode=raw] .cm-scroller": { fontFamily: MONO, fontSize: "0.875rem" },
  ".cm-line": { padding: "0 0.625rem" },
  ".cm-cursor, .cm-dropCursor": { borderLeft: "1.5px solid var(--foreground)" },
  "&.cm-editor .cm-selectionBackground, &.cm-editor.cm-focused > .cm-scroller > .cm-selectionLayer .cm-selectionBackground": {
    background: "var(--accent-subtle)",
  },
  ".cm-placeholder": { color: "var(--muted-foreground)" },

  ".cm-line.cm-md-heading": { fontFamily: DISPLAY, color: "var(--foreground)" },
  ".cm-line.cm-md-h1": { fontSize: "1.75rem", lineHeight: "2.5rem" },
  ".cm-line.cm-md-h2": { fontSize: "1.375rem", lineHeight: "2rem" },
  ".cm-line.cm-md-h3": { fontSize: "1.125rem", lineHeight: "1.75rem" },
  ".cm-md-strong": { fontWeight: "700" },
  ".cm-md-em": { fontStyle: "italic" },
  ".cm-md-strike": { textDecoration: "line-through" },
  ".cm-md-code": {
    fontFamily: MONO,
    fontSize: "0.875em",
    backgroundColor: "var(--secondary)",
    borderRadius: "4px",
    padding: "0.15em 0.3em",
  },
  ".cm-md-link": {
    color: "var(--accent)",
    textDecoration: "underline",
    textDecorationColor: "color-mix(in oklab, currentColor 40%, transparent)",
    textUnderlineOffset: "0.2em",
  },
  ".cm-md-bullet, .cm-md-list-number": { color: "var(--muted-foreground)" },
  ".cm-line.cm-md-quote": {
    marginInlineStart: "0.625rem",
    paddingInlineStart: "0.75rem",
    borderInlineStart: "2px solid var(--accent)",
    color: "var(--muted-foreground)",
  },
  ".cm-md-hr": {
    display: "inline-block",
    width: "100%",
    height: "1px",
    verticalAlign: "middle",
    backgroundColor: "var(--border)",
  },
  ".cm-line.cm-md-fence": {
    marginInline: "0.625rem",
    paddingInline: "0.75rem",
    fontFamily: MONO,
    fontSize: "0.875rem",
    backgroundColor: "var(--card-muted)",
  },
  ".cm-line.cm-md-fence-start": { borderStartStartRadius: "4px", borderStartEndRadius: "4px", paddingTop: "0.25rem" },
  ".cm-line.cm-md-fence-end": { borderEndStartRadius: "4px", borderEndEndRadius: "4px", paddingBottom: "0.25rem" },
  ".cm-line.cm-md-fence-marker": { color: "var(--muted-foreground)", fontSize: "0.75rem" },
  ".cm-line.cm-md-table": { fontFamily: MONO, fontSize: "0.875rem" },
  ".cm-md-image": {
    display: "inline-block",
    maxWidth: "100%",
    maxHeight: "12rem",
    margin: "0.25rem 0",
    verticalAlign: "top",
    border: "1px solid var(--border)",
    borderRadius: "4px",
  },
  ".cm-md-image-broken": { minWidth: "4rem", minHeight: "2rem", backgroundColor: "var(--secondary)" },
  ".cm-md-ref": {
    backgroundColor: "var(--secondary)",
    borderRadius: "4px",
    padding: "0.1em 0.25em",
    boxDecorationBreak: "clone",
    WebkitBoxDecorationBreak: "clone",
  },
  ".cm-md-ref-user": { fontWeight: "700" },
  ".cm-md-ref-issue": { color: "var(--accent)" },
  ".cm-md-ref-change": { fontFamily: MONO, fontSize: "0.875em" },

  // Task checkboxes draw their tick after the fill lands and retract it when cleared, like Checkbox.
  ".cm-md-task": {
    position: "relative",
    display: "inline-flex",
    alignItems: "center",
    justifyContent: "center",
    width: "1rem",
    height: "1rem",
    marginInlineEnd: "0.25rem",
    verticalAlign: "-0.125rem",
    border: "1px solid var(--input)",
    borderRadius: "4px",
    backgroundColor: "var(--background)",
    color: "var(--primary-foreground)",
    transitionProperty: `${THEME_COLORS}, scale`,
    transitionDuration: "var(--duration-base)",
    transitionTimingFunction: EASE_OUT,
  },
  ".cm-md-task:active": { scale: "0.9" },
  ".cm-md-task[data-checked=true]": { borderColor: "var(--primary)", backgroundColor: "var(--primary)" },
  ".cm-md-task svg": { width: "0.75rem", height: "0.75rem", pointerEvents: "none" },
  ".cm-md-task path": {
    strokeDasharray: "1",
    strokeDashoffset: "1",
    opacity: "0",
    transitionProperty: `stroke-dashoffset, opacity, ${THEME_COLORS}`,
    transitionDuration: "var(--duration-fast)",
    transitionTimingFunction: EASE_OUT,
  },
  ".cm-md-task[data-checked=true] path": {
    strokeDashoffset: "0",
    opacity: "1",
    transitionDelay: "var(--delay-draw)",
    transitionDuration: "var(--duration-draw), calc(var(--duration-draw) / 3)",
  },
  ".cm-md-task input": { position: "absolute", inset: "-1px", margin: "0", opacity: "0", cursor: "pointer" },
  ".cm-md-task input:disabled": { cursor: "not-allowed" },
  // Checkbox's inset ring, in the plum family once the box is filled.
  ".cm-md-task:has(input:focus-visible)": {
    outline: "2px solid var(--ring)",
    outlineOffset: "-2px",
  },
  ".cm-md-task[data-checked=true]:has(input:focus-visible)": { outlineColor: "var(--ring-primary)" },

  "&.cm-editor .cm-tooltip": {
    backgroundColor: "var(--popover)",
    color: "var(--popover-foreground)",
    border: "1px solid var(--border)",
    borderRadius: "7px",
    boxShadow: "var(--floating-shadow)",
    overflow: "hidden",
  },
  "&.cm-editor .cm-tooltip.cm-tooltip-autocomplete": {
    animation: `dogwoman-rise-in var(--duration-base) ${EASE_OUT}`,
  },
  "&.cm-editor .cm-tooltip.cm-tooltip-autocomplete > ul": {
    fontFamily: SANS,
    fontSize: "0.875rem",
    lineHeight: "1.125rem",
    maxHeight: "16rem",
    minWidth: "14rem",
    padding: "0.25rem",
  },
  "&.cm-editor .cm-tooltip.cm-tooltip-autocomplete > ul > li": {
    display: "flex",
    alignItems: "baseline",
    gap: "0.75rem",
    padding: "0.375rem 0.5rem",
    borderRadius: "4px",
    color: "var(--popover-foreground)",
  },
  "&.cm-editor .cm-tooltip.cm-tooltip-autocomplete > ul > li[aria-selected]": {
    backgroundColor: "var(--secondary)",
    color: "var(--foreground)",
  },
  ".cm-completionDetail": {
    marginInlineStart: "auto",
    fontStyle: "normal",
    fontSize: "0.75rem",
    color: "var(--muted-foreground)",
  },
  ".cm-completionMatchedText": { textDecoration: "none", fontWeight: "700" },
  ".cm-md-completion-change .cm-completionLabel": { fontFamily: MONO, fontSize: "0.8125rem" },
})

const NO_COMPLETIONS: Record<string, true> = {
  InlineCode: true,
  FencedCode: true,
  CodeBlock: true,
  URL: true,
  Autolink: true,
  HTMLBlock: true,
  CommentBlock: true,
}
const anchoredTriggers = new WeakMap<RegExp, RegExp>()

function matchTrigger(context: CompletionContext, trigger: MarkdownCompletionProvider["trigger"]) {
  if (trigger === "@" || trigger === "#") {
    const match = context.matchBefore(trigger === "@" ? /(?<![\w@`])@[\w.-]*$/ : /(?<![\w#&`])#[\w.-]*$/)
    if (!match) return null
    const query = match.text.slice(1)
    // A bare `#` at a line start is usually a heading on its way.
    const line = context.state.doc.lineAt(match.from)
    if (trigger === "#" && !query && !context.explicit && line.text.slice(0, match.from - line.from).trim() === "") {
      return null
    }
    return { from: match.from, query }
  }
  let anchored = anchoredTriggers.get(trigger)
  if (!anchored) {
    anchored = new RegExp(trigger.source.endsWith("$") ? trigger.source : `(?:${trigger.source})$`, trigger.flags.replace(/[gy]/g, ""))
    anchoredTriggers.set(trigger, anchored)
  }
  const match = context.matchBefore(anchored)
  if (!match || !match.text || /\w/.test(context.state.sliceDoc(match.from - 1, match.from))) return null
  return { from: match.from, query: match.text }
}

function applyItem(item: MarkdownCompletionItem) {
  return (view: EditorView, completion: Completion, from: number, to: number) => {
    const next = view.state.sliceDoc(to, to + 1)
    const text = item.insert + (next === "" || next === "\n" ? " " : "")
    view.dispatch({
      changes: { from, to, insert: text },
      selection: EditorSelection.cursor(from + text.length),
      effects: addReference.of({ from, to: from + item.insert.length, kind: item.kind }),
      annotations: pickedCompletion.of(completion),
      userEvent: "input.complete",
    })
  }
}

function completionSource(providers: () => MarkdownCompletionProvider[] | undefined): CompletionSource {
  return async (context): Promise<CompletionResult | null> => {
    const list = providers()
    if (!list?.length || insideAny(context.state, Math.max(0, context.pos - 1), NO_COMPLETIONS)) return null
    for (const provider of list) {
      const match = matchTrigger(context, provider.trigger)
      if (!match) continue
      const items = await provider.search(match.query)
      if (context.aborted) return null
      if (!items.length) continue
      return {
        from: match.from,
        filter: false,
        options: items.map((item) => ({
          label: item.label,
          detail: item.detail,
          type: item.kind,
          apply: applyItem(item),
        })),
      }
    }
    return null
  }
}

let codeLanguages: readonly LanguageDescription[] | null = null
let codeLanguagesLoad: Promise<readonly LanguageDescription[]> | null = null

function loadCodeLanguages() {
  codeLanguagesLoad ??= import("@codemirror/language-data").then((module) => (codeLanguages = module.languages))
  return codeLanguagesLoad
}

/* The editor's own paste handler links URLs over every selection, so the package's main-only one is off. */
function markdownSupport() {
  return markdown({
    base: markdownLanguage,
    codeLanguages: codeLanguages ? [...codeLanguages] : [],
    extensions: editorLimits,
    pasteURLAsLink: false,
  })
}

const STORAGE_PREFIX = "dogwoman-markdown-editor-mode:"

function storedRawMode(variant: MarkdownEditorVariant): boolean | null {
  try {
    const stored = window.localStorage.getItem(STORAGE_PREFIX + variant)
    return stored === "raw" ? true : stored === "preview" ? false : null
  } catch {
    return null
  }
}

function storeRawMode(variant: MarkdownEditorVariant, raw: boolean) {
  try {
    window.localStorage.setItem(STORAGE_PREFIX + variant, raw ? "raw" : "preview")
  } catch {
    // Blocked storage or a full quota: the choice lasts until the page reloads.
  }
}

/* The mode before any stored choice is read, the same on the server and in the first client render. */
function fallbackRawMode(variant: MarkdownEditorVariant, defaultRawMode: boolean | undefined) {
  return defaultRawMode ?? variant === "document"
}

/*
 * Glides the frame to the editor's new height when a line wraps, is added or is deleted, like
 * Textarea. The ResizeObserver runs after layout and before paint, so the glide starts in the
 * keystroke's frame. The frame clips only while it glides, so completions are never cut off.
 */
function glideFrame(frame: HTMLElement, editor: HTMLElement) {
  let last: number | null = null
  let glide: Animation | null = null
  const observer = new ResizeObserver(([entry]) => {
    const next = entry.borderBoxSize?.[0]?.blockSize ?? editor.offsetHeight
    const previous = last
    last = next
    // A hidden panel reports 0; showing it again shouldn't grow from nothing.
    if (!previous || !next || Math.abs(previous - next) < 0.5) return
    if (prefersReducedMotion()) return
    const border = frame.offsetHeight - frame.clientHeight
    const start = glide ? parseFloat(getComputedStyle(frame).height) : previous + border
    glide?.cancel()
    glide = frame.animate(
      { height: [`${start}px`, `${next + border}px`], overflow: ["clip", "clip"] },
      { duration: durationMs("base"), easing: EASE_OUT }
    )
    glide.onfinish = () => (glide = null)
  })
  observer.observe(editor)
  return () => {
    observer.disconnect()
    glide?.cancel()
  }
}

/* Marks document updates that come from a controlled `value`, which onChange must not echo. */
const externalChange = Annotation.define<boolean>()

/* The smallest replacement that turns `from` into `to`, so the cursor keeps its place. */
function diffDocs(from: string, to: string): ChangeSpec {
  let start = 0
  const max = Math.min(from.length, to.length)
  while (start < max && from.charCodeAt(start) === to.charCodeAt(start)) start++
  let end = 0
  while (
    end < max - start &&
    from.charCodeAt(from.length - 1 - end) === to.charCodeAt(to.length - 1 - end)
  ) {
    end++
  }
  return { from: start, to: from.length - end, insert: to.slice(start, to.length - end) }
}

type Shortcut = { key: string; label?: string; shift?: boolean; keys?: string[] }

const tooltipKbd =
  "h-4 min-w-4 border-transparent bg-[color-mix(in_oklab,var(--primary-foreground)_16%,transparent)] px-0.5 text-[0.6875rem] text-(--tooltip-muted-foreground)"

function ShortcutKeys({ shortcut }: { shortcut: Shortcut }) {
  return (
    <KbdGroup data-slot="markdown-editor-shortcut" className="gap-0.5">
      <Kbd keys={isApplePlatform() ? "Meta" : "Control"} className={tooltipKbd}>
        {isApplePlatform() ? "⌘" : "Ctrl"}
      </Kbd>
      {shortcut.shift && (
        <Kbd keys="Shift" className={tooltipKbd}>
          ⇧
        </Kbd>
      )}
      <Kbd keys={shortcut.keys ?? shortcut.key} className={tooltipKbd}>
        {shortcut.label ?? shortcut.key.toUpperCase()}
      </Kbd>
    </KbdGroup>
  )
}

function ariaShortcut(shortcut: Shortcut | undefined) {
  if (!shortcut) return undefined
  return [isApplePlatform() ? "Meta" : "Control", shortcut.shift && "Shift", shortcut.key.toUpperCase()].filter(Boolean).join("+")
}

function ToolbarTooltip({ label, shortcut, children }: { label: string; shortcut?: Shortcut; children: React.ReactElement }) {
  return (
    <Tooltip>
      <TooltipTrigger render={children} />
      <TooltipContent>
        {shortcut ? (
          <span className="flex items-center gap-2">
            {label}
            <ShortcutKeys shortcut={shortcut} />
          </span>
        ) : (
          label
        )}
      </TooltipContent>
    </Tooltip>
  )
}

type ToolbarAction = {
  id: FormatName
  label: string
  icon: React.ComponentProps<typeof HugeiconsIcon>["icon"]
  command: Command
  shortcut?: Shortcut
}

const inlineActions: ToolbarAction[] = [
  { id: "bold", label: "Bold", icon: TextBoldIcon, command: toggleBold, shortcut: { key: "b" } },
  { id: "italic", label: "Italic", icon: TextItalicIcon, command: toggleItalic, shortcut: { key: "i" } },
  { id: "code", label: "Code", icon: CodeIcon, command: toggleInlineCode, shortcut: { key: "e" } },
  { id: "link", label: "Link", icon: Link01Icon, command: toggleLink, shortcut: { key: "k" } },
]

const blockActions: ToolbarAction[] = [
  { id: "quote", label: "Quote", icon: QuoteDownIcon, command: toggleQuote },
  { id: "codeblock", label: "Code block", icon: CodeSquareIcon, command: toggleCodeBlock },
  {
    id: "bullet",
    label: "Bulleted list",
    icon: LeftToRightListBulletIcon,
    command: toggleBulletList,
    shortcut: { key: "8", shift: true, keys: ["8", "*"] },
  },
  {
    id: "ordered",
    label: "Numbered list",
    icon: LeftToRightListNumberIcon,
    command: toggleOrderedList,
    shortcut: { key: "7", shift: true, keys: ["7", "&"] },
  },
  { id: "task", label: "Task list", icon: CheckListIcon, command: toggleTaskList },
]

/* `split` is Side by side: the text and its preview in two columns. */
type EditorTab = "write" | "preview" | "split"

/* Two columns need this much room, as in DiffView. Below it, one pane shows at a time. */
const WIDE_QUERY = "(min-width: 1024px)"

/* How long Side by side waits after a keystroke before it renders the preview again, in milliseconds. */
const PREVIEW_DELAY = 250

const PREVIEW_FAILED = <p className="text-muted-foreground">Couldn't render the preview.</p>

/* Shows that a preview failed to render, in place of the page with the text. The next preview tries again. */
class PreviewBoundary extends React.Component<
  { children: React.ReactNode },
  { children: React.ReactNode; failed: boolean }
> {
  state = { children: this.props.children, failed: false }

  static getDerivedStateFromError() {
    return { failed: true }
  }

  static getDerivedStateFromProps(
    props: { children: React.ReactNode },
    state: { children: React.ReactNode; failed: boolean }
  ) {
    return props.children === state.children ? null : { children: props.children, failed: false }
  }

  render() {
    return this.state.failed ? PREVIEW_FAILED : this.props.children
  }
}

type MarkdownEditorProps = {
  value?: string
  defaultValue?: string
  onChange?: (value: string) => void
  /** `document` for wikis, READMEs and release notes; `comment` for issues and review comments. */
  variant?: MarkdownEditorVariant
  placeholder?: string
  disabled?: boolean
  autoFocus?: boolean
  /** Extra CodeMirror extensions, such as a Yjs binding. */
  extensions?: Extension[]
  /** Raw markdown (`true`) or live preview (`false`) when no choice is remembered for the variant. */
  defaultRawMode?: boolean
  completions?: MarkdownCompletionProvider[]
  /** Uploads a pasted or dropped file. Without it, files are ignored. */
  onUpload?: (file: File) => Promise<MarkdownUploadResult>
  /**
   * Renders the preview, which the document variant also shows beside the text. The editor ships no
   * renderer, so the preview matches published output.
   */
  renderPreview?: (markdown: string) => Promise<React.ReactNode>
  /** Comment variant: Mod-Enter and the submit button. */
  onSubmit?: (value: string) => void
  /** Comment variant: Escape and the cancel button. */
  onCancel?: () => void
  submitLabel?: string
  /** Comment variant in review: lines that "Suggest a change" puts in a ```suggestion block. */
  suggestion?: { lines: string[] }
  /** Goes on the textbox, so `<FieldLabel htmlFor={id}>` labels it. */
  id?: string
  "aria-label"?: string
  "aria-labelledby"?: string
  "aria-describedby"?: string
  "aria-invalid"?: boolean | "true" | "false"
  className?: string
}

function MarkdownEditor({
  value,
  defaultValue = "",
  onChange,
  variant = "document",
  placeholder,
  disabled = false,
  autoFocus = false,
  extensions,
  defaultRawMode,
  completions,
  onUpload,
  renderPreview,
  onSubmit,
  onCancel,
  submitLabel = "Comment",
  suggestion,
  id,
  "aria-label": ariaLabel,
  "aria-labelledby": ariaLabelledBy,
  "aria-describedby": ariaDescribedBy,
  "aria-invalid": ariaInvalid,
  className,
}: MarkdownEditorProps) {
  const frameRef = React.useRef<HTMLDivElement>(null)
  const hostRef = React.useRef<HTMLDivElement>(null)
  const toolbarRef = React.useRef<HTMLDivElement>(null)
  const fileInputRef = React.useRef<HTMLInputElement>(null)
  const viewRef = React.useRef<EditorView | null>(null)
  const [compartments] = React.useState(() => ({
    language: new Compartment(),
    mode: new Compartment(),
    attributes: new Compartment(),
    content: new Compartment(),
    editable: new Compartment(),
    placeholder: new Compartment(),
    user: new Compartment(),
  }))

  // Storage is read after mount, so server and hydration renders agree.
  const [mode, setMode] = React.useState(() => ({ variant, raw: fallbackRawMode(variant, defaultRawMode) }))
  let raw = mode.raw
  if (mode.variant !== variant) {
    raw = storedRawMode(variant) ?? fallbackRawMode(variant, defaultRawMode)
    setMode({ variant, raw })
  }

  const [formats, setFormats] = React.useState<FormatName[]>([])
  const [blank, setBlank] = React.useState(() => (value ?? defaultValue).trim() === "")
  const [announcement, setAnnouncement] = React.useState({ text: "", key: 0 })
  const announce = React.useCallback((text: string) => setAnnouncement((last) => ({ text, key: last.key + 1 })), [])

  // The latest props, for CodeMirror callbacks created once. `docChanged` refreshes an open Preview.
  const latest = React.useRef({
    onChange,
    onSubmit,
    onCancel,
    onUpload,
    completions,
    variant,
    announce,
    docChanged: (_text: string) => {},
  })
  const lastValue = React.useRef(value ?? defaultValue)

  const [labelledBy, setLabelledBy] = React.useState<string | undefined>()
  const labelId = ariaLabelledBy ?? labelledBy
  const invalid = ariaInvalid === true || ariaInvalid === "true"
  const contentAttributes = React.useMemo(
    () =>
      EditorView.contentAttributes.of({
        "data-slot": "markdown-editor-content",
        role: "textbox",
        "aria-multiline": "true",
        spellcheck: "true",
        autocorrect: "on",
        autocapitalize: "sentences",
        ...(id ? { id } : {}),
        ...(labelId ? { "aria-labelledby": labelId } : { "aria-label": ariaLabel ?? "Markdown" }),
        ...(ariaDescribedBy ? { "aria-describedby": ariaDescribedBy } : {}),
        ...(invalid ? { "aria-invalid": "true" } : {}),
      }),
    [id, labelId, ariaLabel, ariaDescribedBy, invalid]
  )

  const focusToolbar = React.useCallback(() => {
    const toolbar = toolbarRef.current
    const item = toolbar?.querySelector<HTMLElement>('[tabindex="0"]') ?? toolbar?.querySelector<HTMLElement>("button")
    if (!item) return false
    item.focus()
    return true
  }, [])

  // Create the view once; later prop changes reconfigure it without touching the document.
  React.useLayoutEffect(() => {
    const host = hostRef.current
    if (!host) return
    const submit: Command = (view) => {
      const { variant: current, onSubmit: submitHandler } = latest.current
      if (current !== "comment" || !submitHandler) return false
      const text = view.state.doc.toString()
      if (text.trim()) submitHandler(text)
      return true
    }
    const cancel: Command = () => {
      const { variant: current, onCancel: cancelHandler } = latest.current
      if (current !== "comment" || !cancelHandler) return false
      cancelHandler()
      return true
    }

    const view = new EditorView({
      parent: host,
      state: EditorState.create({
        doc: lastValue.current,
        extensions: [
          // Base UI closes an enclosing Dialog or Popover from a keydown listener on the document.
          // An Escape this editor visibly uses (closing the completion list, or cancel) stops there,
          // so one press closes one layer. This runs before the keymaps, which would close the list
          // first. A completion still pending with no list shown lets Escape through.
          Prec.highest(
            EditorView.domEventHandlers({
              keydown(event, view) {
                if (event.key !== "Escape" || event.isComposing) return false
                const { variant: current, onCancel: cancelHandler } = latest.current
                if (view.dom.querySelector(".cm-tooltip-autocomplete") || (current === "comment" && cancelHandler)) {
                  event.stopPropagation()
                }
                return false
              },
            })
          ),
          Prec.high(
            keymap.of([
              { key: "Mod-b", run: toggleBold },
              { key: "Mod-i", run: toggleItalic },
              { key: "Mod-e", run: toggleInlineCode },
              { key: "Mod-k", run: toggleLink },
              { key: "Mod-Shift-8", run: toggleBulletList },
              { key: "Mod-Shift-7", run: toggleOrderedList },
              { key: "Mod-Enter", run: submit },
              { key: "Escape", run: cancel },
              { key: "Alt-F10", run: focusToolbar },
            ])
          ),
          // Only `\n` splits lines, so a `\r\n` document comes back with its `\r`s intact.
          EditorState.lineSeparator.of("\n"),
          // Mod-click adds cursors, and every command works on all of them.
          EditorState.allowMultipleSelections.of(true),
          history(),
          drawSelection(),
          EditorView.lineWrapping,
          keymap.of([...defaultKeymap, ...historyKeymap]),
          compartments.language.of(markdownSupport()),
          syntaxHighlighting(highlightStyle),
          editorTheme,
          referencesField,
          uploadsField,
          uploadShimmer,
          autocompletion({
            override: [completionSource(() => latest.current.completions)],
            icons: false,
            optionClass: (completion) => (completion.type ? `cm-md-completion-${completion.type}` : ""),
          }),
          EditorView.domEventHandlers({
            paste(event, view) {
              const data = event.clipboardData
              if (!data) return false
              if (view.state.readOnly) {
                event.preventDefault()
                return true
              }
              const files = Array.from(data.files)
              const upload = latest.current.onUpload
              const text = data.getData("text/plain")
              if (files.length && upload) {
                event.preventDefault()
                uploadFiles(view, files, upload, latest.current.announce)
                return true
              }
              // Without onUpload, files are ignored. CodeMirror would paste nothing over the selection.
              if (files.length && !text && !data.getData("text/html")) {
                event.preventDefault()
                return true
              }
              const url = text.trim()
              if (URL_TEXT.test(url) && view.state.selection.ranges.some((range) => !range.empty)) {
                event.preventDefault()
                view.dispatch(
                  view.state.changeByRange((range) =>
                    range.empty
                      ? { changes: { from: range.from, insert: url }, range: EditorSelection.cursor(range.from + url.length) }
                      : {
                          changes: [
                            { from: range.from, insert: "[" },
                            { from: range.to, insert: `](${url})` },
                          ],
                          range: EditorSelection.cursor(range.to + url.length + 3),
                        }
                  ),
                  { userEvent: "input.paste", scrollIntoView: true }
                )
                return true
              }
              // HTML-only clipboards paste as their text content.
              const html = data.getData("text/html")
              if (!text && html) {
                event.preventDefault()
                const plain = new DOMParser().parseFromString(html, "text/html").body.textContent ?? ""
                view.dispatch(view.state.replaceSelection(plain), { userEvent: "input.paste", scrollIntoView: true })
                return true
              }
              return false
            },
            drop(event, view) {
              const files = Array.from(event.dataTransfer?.files ?? [])
              if (!files.length) return false
              // CodeMirror would insert a dropped file's text. Files only arrive through onUpload.
              event.preventDefault()
              const upload = latest.current.onUpload
              if (!upload || view.state.readOnly) return true
              const at = view.posAtCoords({ x: event.clientX, y: event.clientY }) ?? view.state.selection.main.head
              uploadFiles(view, files, upload, latest.current.announce, at)
              return true
            },
          }),
          EditorView.updateListener.of((update) => {
            if (update.docChanged) {
              const text = update.state.doc.toString()
              setBlank(text.trim() === "")
              if (!update.transactions.some((tr) => tr.annotation(externalChange))) {
                lastValue.current = text
                latest.current.onChange?.(text)
              }
              latest.current.docChanged(text)
            }
            if (update.docChanged || update.selectionSet) {
              const next = activeFormats(update.state)
              setFormats((current) => (current.join() === next.join() ? current : next))
            }
          }),
          compartments.mode.of(raw ? [] : livePreview),
          compartments.attributes.of(EditorView.editorAttributes.of({ "data-variant": variant, "data-mode": raw ? "raw" : "preview" })),
          compartments.content.of(contentAttributes),
          compartments.editable.of([EditorView.editable.of(!disabled), EditorState.readOnly.of(disabled)]),
          compartments.placeholder.of(placeholder ? placeholderText(placeholder) : []),
          compartments.user.of(extensions ?? []),
        ],
      }),
    })
    viewRef.current = view
    const stopGlide = frameRef.current ? glideFrame(frameRef.current, view.dom) : () => {}
    if (autoFocus) view.focus()

    if (!codeLanguages) {
      loadCodeLanguages().then(
        () => {
          if (viewRef.current === view) view.dispatch({ effects: compartments.language.reconfigure(markdownSupport()) })
        },
        () => {
          // Fences stay unhighlighted if the language list fails to load.
        }
      )
    }

    return () => {
      stopGlide()
      view.destroy()
      viewRef.current = null
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  // Reconfigure without document changes. Skipped when nothing changed, such as on mount.
  const restoringMode = React.useRef(false)
  const configured = React.useRef({ raw, variant, contentAttributes, disabled, placeholder, extensions })
  React.useLayoutEffect(() => {
    const view = viewRef.current
    const last = configured.current
    if (!view) return
    const effects: StateEffect<unknown>[] = []
    if (last.raw !== raw) effects.push(compartments.mode.reconfigure(raw ? [] : livePreview))
    if (last.raw !== raw || last.variant !== variant) {
      effects.push(
        compartments.attributes.reconfigure(
          EditorView.editorAttributes.of({ "data-variant": variant, "data-mode": raw ? "raw" : "preview" })
        )
      )
    }
    if (last.contentAttributes !== contentAttributes) effects.push(compartments.content.reconfigure(contentAttributes))
    if (last.disabled !== disabled) {
      effects.push(compartments.editable.reconfigure([EditorView.editable.of(!disabled), EditorState.readOnly.of(disabled)]))
    }
    if (last.placeholder !== placeholder) {
      effects.push(compartments.placeholder.reconfigure(placeholder ? placeholderText(placeholder) : []))
    }
    const sameExtensions =
      last.extensions === extensions ||
      (last.extensions?.length === extensions?.length && (extensions ?? []).every((extension, index) => last.extensions?.[index] === extension))
    if (!sameExtensions) effects.push(compartments.user.reconfigure(extensions ?? []))
    configured.current = { raw, variant, contentAttributes, disabled, placeholder, extensions }
    if (effects.length) view.dispatch({ effects })

    // Switching between raw and live preview fades the text back in, so the font swap reads as one change.
    // Restoring the remembered mode after mount happens before paint, so it doesn't fade.
    if (last.raw !== raw && !restoringMode.current) {
      view.contentDOM.animate({ opacity: [0.4, 1] }, { duration: durationMs("slow"), easing: EASE_OUT })
    }
    restoringMode.current = false
  }, [compartments, raw, variant, contentAttributes, disabled, placeholder, extensions])

  // The remembered raw or preview choice. Read after mount, so the server render and hydration match.
  React.useLayoutEffect(() => {
    const stored = storedRawMode(variant)
    if (stored === null || stored === raw) return
    restoringMode.current = true
    setMode({ variant, raw: stored })
    // Only on mount; later variant changes read storage while rendering.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  // A controlled value only reaches the document when it differs from it.
  React.useLayoutEffect(() => {
    const view = viewRef.current
    if (value === undefined || !view || value === lastValue.current) return
    lastValue.current = value
    const current = view.state.doc.toString()
    if (current === value) return
    view.dispatch({
      changes: diffDocs(current, value),
      annotations: [externalChange.of(true), Transaction.addToHistory.of(false)],
    })
  }, [value])

  // `<label for={id}>` can't label a contenteditable on its own, so link it up and let a click focus the editor.
  React.useLayoutEffect(() => {
    if (!id || ariaLabelledBy) {
      setLabelledBy(undefined)
      return
    }
    const labels = Array.from(document.querySelectorAll<HTMLLabelElement>(`label[for="${CSS.escape(id)}"]`))
    labels.forEach((label, index) => {
      if (!label.id) label.id = `${id}-label${index ? `-${index}` : ""}`
    })
    setLabelledBy(labels.length ? labels.map((label) => label.id).join(" ") : undefined)
    const focus = () => viewRef.current?.focus()
    for (const label of labels) label.addEventListener("click", focus)
    return () => {
      for (const label of labels) label.removeEventListener("click", focus)
    }
  }, [id, ariaLabelledBy])

  const run = (command: Command) => {
    const view = viewRef.current
    if (!view) return
    command(view)
    view.focus()
  }

  const setRaw = (next: boolean) => {
    setMode({ variant, raw: next })
    storeRawMode(variant, next)
  }

  const comment = variant === "comment"
  const wide = useMediaQuery(WIDE_QUERY)
  const [picked, setPicked] = React.useState<EditorTab>("write")
  // A window that gets too narrow for both shows the text.
  const tab = picked === "split" && (comment || !wide) ? "write" : picked
  const [preview, setPreview] = React.useState<{ markdown: string; content: React.ReactNode } | null>(null)
  const [previewLoading, setPreviewLoading] = React.useState(false)
  const [previewHeight, setPreviewHeight] = React.useState<number>()
  const previewRequest = React.useRef(0)
  const previewTimer = React.useRef<number | undefined>(undefined)
  const previewRef = React.useRef<HTMLDivElement>(null)
  React.useEffect(() => () => window.clearTimeout(previewTimer.current), [])

  /* With `refresh`, the current preview stays up until the new one replaces it, instead of a skeleton. */
  const requestPreview = (markdownText: string, refresh: boolean) => {
    if (!renderPreview) return
    const request = ++previewRequest.current
    if (markdownText.trim() === "") {
      setPreview({ markdown: markdownText, content: null })
      setPreviewLoading(false)
      return
    }
    if (!refresh) setPreviewLoading(true)
    renderPreview(markdownText).then(
      (content) => {
        if (request !== previewRequest.current) return
        setPreview({ markdown: markdownText, content })
        setPreviewLoading(false)
      },
      () => {
        if (request !== previewRequest.current) return
        setPreview({
          markdown: "",
          content: PREVIEW_FAILED,
        })
        setPreviewLoading(false)
      }
    )
  }

  const showTab = (next: EditorTab) => {
    if (next !== "write" && renderPreview) {
      const markdownText = viewRef.current?.state.doc.toString() ?? lastValue.current
      setPreviewHeight(next === "preview" ? frameRef.current?.offsetHeight : undefined)
      if (preview?.markdown !== markdownText) requestPreview(markdownText, false)
    }
    setPicked(next)
  }

  // Side by side, the preview follows the text: the same share of each is scrolled away.
  React.useEffect(() => {
    if (tab !== "split") return
    const scroller = viewRef.current?.scrollDOM
    const follow = () => {
      const pane = previewRef.current
      if (!scroller || !pane) return
      const share = scroller.scrollTop / Math.max(1, scroller.scrollHeight - scroller.clientHeight)
      pane.scrollTop = share * (pane.scrollHeight - pane.clientHeight)
    }
    scroller?.addEventListener("scroll", follow, { passive: true })
    return () => scroller?.removeEventListener("scroll", follow)
  }, [tab])

  // Another renderer, such as for another version of the page, renders an open preview again.
  const renderer = React.useRef(renderPreview)
  React.useEffect(() => {
    if (renderer.current === renderPreview) return
    renderer.current = renderPreview
    if (tab === "write") setPreview(null)
    else requestPreview(viewRef.current?.state.doc.toString() ?? lastValue.current, true)
  })

  // Typing side by side renders the preview again, and so does an upload landing or a controlled
  // value changing while Preview is open.
  React.useLayoutEffect(() => {
    latest.current = {
      onChange,
      onSubmit,
      onCancel,
      onUpload,
      completions,
      variant,
      announce,
      docChanged: (text) => {
        window.clearTimeout(previewTimer.current)
        if (tab === "preview") requestPreview(text, true)
        if (tab === "split") {
          previewTimer.current = window.setTimeout(() => requestPreview(text, true), PREVIEW_DELAY)
        }
      },
    }
  })

  const previewToggleLabel = comment ? "Markdown source" : "Live preview"
  const previewTogglePressed = comment ? raw : !raw
  const toolbarHidden = tab === "preview"

  const toolbar = (
    <Toolbar.Root
      ref={toolbarRef}
      data-slot="markdown-editor-toolbar"
      aria-label="Formatting"
      disabled={disabled}
      inert={toolbarHidden}
      className={cn(
        "flex flex-wrap items-center gap-1 pb-1",
        renderPreview && "ms-auto",
        "transition-[opacity,translate,var(--theme-color-properties)] duration-base ease-out",
        toolbarHidden && "opacity-0",
        // The document variant keeps its toolbar out of the way until the editor has focus.
        !comment &&
          !toolbarHidden &&
          "pointer-events-none translate-y-0.5 opacity-0 duration-fast group-focus-within/markdown-editor:pointer-events-auto group-focus-within/markdown-editor:translate-y-0 group-focus-within/markdown-editor:opacity-100 group-focus-within/markdown-editor:duration-base"
      )}
    >
      {[inlineActions, blockActions].map((actions, index) => (
        <ToggleGroup
          key={index}
          type="multiple"
          size="sm"
          value={formats}
          aria-label={index === 0 ? "Text style" : "Blocks"}
        >
          {actions.map((action) => (
            <ToolbarTooltip key={action.id} label={action.label} shortcut={action.shortcut}>
              <Toolbar.Button
                render={
                  <ToggleGroupItem
                    value={action.id}
                    aria-label={action.label}
                    aria-keyshortcuts={ariaShortcut(action.shortcut)}
                    className="px-1.5"
                    onMouseDown={(event) => event.preventDefault()}
                    onClick={() => run(action.command)}
                  />
                }
              >
                <HugeiconsIcon icon={action.icon} />
              </Toolbar.Button>
            </ToolbarTooltip>
          ))}
        </ToggleGroup>
      ))}
      {completions?.some((provider) => provider.trigger === "@") && (
        <ToolbarTooltip label="Mention">
          <Toolbar.Button
            render={
              <Button
                variant="ghost"
                size="icon-sm"
                aria-label="Mention"
                onMouseDown={(event) => event.preventDefault()}
                onClick={() => run(insertMention)}
              />
            }
          >
            <HugeiconsIcon icon={AtIcon} />
          </Toolbar.Button>
        </ToolbarTooltip>
      )}
      {onUpload && (
        <ToolbarTooltip label="Attach files">
          <Toolbar.Button
            render={
              <Button
                variant="ghost"
                size="icon-sm"
                aria-label="Attach files"
                onMouseDown={(event) => event.preventDefault()}
                onClick={() => fileInputRef.current?.click()}
              />
            }
          >
            <HugeiconsIcon icon={Attachment01Icon} />
          </Toolbar.Button>
        </ToolbarTooltip>
      )}
      {suggestion && (
        <ToolbarTooltip label="Suggest a change">
          <Toolbar.Button
            render={
              <Button
                variant="ghost"
                size="icon-sm"
                aria-label="Suggest a change"
                onMouseDown={(event) => event.preventDefault()}
                onClick={() => run(insertSuggestion(suggestion.lines))}
              />
            }
          >
            <HugeiconsIcon icon={FileEditIcon} />
          </Toolbar.Button>
        </ToolbarTooltip>
      )}
      <Toolbar.Separator data-slot="markdown-editor-toolbar-separator" className="mx-0.5 h-4 w-px bg-border" />
      <ToolbarTooltip label={previewToggleLabel}>
        <Toolbar.Button
          render={
            <Toggle
              size="sm"
              aria-label={previewToggleLabel}
              pressed={previewTogglePressed}
              onPressedChange={(pressed) => setRaw(comment ? pressed : !pressed)}
              onMouseDown={(event) => event.preventDefault()}
            />
          }
        >
          <HugeiconsIcon icon={comment ? SourceCodeIcon : ViewIcon} />
        </Toolbar.Button>
      </ToolbarTooltip>
    </Toolbar.Root>
  )

  const frameClassName = cn(
    "relative w-full min-w-0 rounded-sm border border-input bg-background text-foreground",
    "outline-solid outline-0 outline-transparent",
    "transition-[outline-width,outline-offset,var(--theme-color-properties)] duration-base ease-out",
    "data-invalid:animate-shake data-invalid:outline-2 data-invalid:-outline-offset-2 data-invalid:outline-destructive"
  )

  return (
    <div
      data-slot="markdown-editor"
      data-variant={variant}
      data-mode={raw ? "raw" : "preview"}
      data-view={tab}
      data-disabled={disabled || undefined}
      className={cn("group/markdown-editor flex w-full min-w-0 flex-col gap-2", className)}
    >
      <Tabs value={tab} onValueChange={(next) => showTab(next as EditorTab)} className="gap-2">
        <div data-slot="markdown-editor-header" className="flex min-h-8 flex-wrap items-end gap-x-3 gap-y-1">
          {renderPreview && (
            <TabsList className="w-auto gap-3 border-b-0">
              <TabsTrigger value="write">Write</TabsTrigger>
              <TabsTrigger value="preview">Preview</TabsTrigger>
              {!comment && wide && <TabsTrigger value="split">Side by side</TabsTrigger>}
            </TabsList>
          )}
          {toolbar}
        </div>
        <div className={cn(tab === "split" && "grid grid-cols-2 items-stretch gap-4")}>
          {/* The editor inside takes focus, so the panel itself stays out of the tab order. */}
          <TabsContent value={tab === "split" ? "split" : "write"} keepMounted tabIndex={-1} className="min-w-0 outline-none">
            <div
              ref={frameRef}
              data-slot="markdown-editor-frame"
              data-invalid={invalid || undefined}
              data-disabled={disabled || undefined}
              className={cn(
                frameClassName,
                "has-[[data-slot=markdown-editor-content]:focus-visible]:outline-2 has-[[data-slot=markdown-editor-content]:focus-visible]:-outline-offset-2 has-[[data-slot=markdown-editor-content]:focus-visible]:outline-ring",
                "data-disabled:cursor-not-allowed data-disabled:bg-disabled data-disabled:text-disabled-foreground",
                tab === "split" && "[&_.cm-scroller]:max-h-[70dvh]"
              )}
            >
              <div ref={hostRef} data-slot="markdown-editor-surface" />
            </div>
          </TabsContent>
          {renderPreview && (
            <TabsContent
              value={tab === "split" ? "split" : "preview"}
              className="min-w-0"
              // Both columns belong to the tab Side by side, whose name says nothing of this one.
              {...(tab === "split" && { "aria-label": "Preview", "aria-labelledby": undefined })}
            >
              <div
                ref={previewRef}
                data-slot="markdown-editor-preview"
                className={cn(
                  frameClassName,
                  "px-2.5 py-2 font-sans text-body",
                  tab === "split" && "max-h-[70dvh] min-h-full overflow-y-auto"
                )}
                style={{ minHeight: previewHeight }}
              >
                {/*
                 * A skeleton measured from the last preview, which is usually close to the next one.
                 * Before the first preview there's nothing to measure, so three lines stand in.
                 */}
                <Skeleton
                  loading={previewLoading}
                  label="Rendering preview"
                  skeleton={
                    preview?.content == null ? (
                      <div className="flex flex-col gap-2 py-1">
                        <SkeletonBox className="h-4 w-3/4" />
                        <SkeletonBox className="h-4 w-full" />
                        <SkeletonBox className="h-4 w-1/2" />
                      </div>
                    ) : undefined
                  }
                >
                  <PreviewBoundary>
                    {preview?.content ?? <p className="text-muted-foreground">Nothing to preview</p>}
                  </PreviewBoundary>
                </Skeleton>
              </div>
            </TabsContent>
          )}
        </div>
      </Tabs>

      {comment && (onSubmit || onCancel) && (
        <div data-slot="markdown-editor-actions" className="flex items-center justify-end gap-2">
          {onCancel && (
            <Button variant="ghost" size="sm" disabled={disabled} onClick={onCancel}>
              Cancel
            </Button>
          )}
          {onSubmit && (
            <Tooltip>
              <TooltipTrigger
                render={
                  <Button
                    size="sm"
                    disabled={disabled || blank}
                    onClick={() => onSubmit(viewRef.current?.state.doc.toString() ?? lastValue.current)}
                  />
                }
              >
                {submitLabel}
              </TooltipTrigger>
              <TooltipContent>
                <ShortcutKeys shortcut={{ key: "Enter", label: "↵" }} />
              </TooltipContent>
            </Tooltip>
          )}
        </div>
      )}

      {onUpload && (
        <input
          ref={fileInputRef}
          type="file"
          multiple
          hidden
          tabIndex={-1}
          onChange={(event) => {
            const files = Array.from(event.currentTarget.files ?? [])
            event.currentTarget.value = ""
            const view = viewRef.current
            if (!view || !files.length) return
            uploadFiles(view, files, onUpload, announce)
            view.focus()
          }}
        />
      )}
      <span role="status" aria-live="polite" className="sr-only">
        <span key={announcement.key}>{announcement.text}</span>
      </span>
    </div>
  )
}

export {
  MarkdownEditor,
  changeIdTrigger,
  toggleBold,
  toggleItalic,
  toggleInlineCode,
  toggleLink,
  toggleCodeBlock,
  toggleQuote,
  toggleBulletList,
  toggleOrderedList,
  toggleTaskList,
  insertSuggestion,
  insertMention,
  type MarkdownEditorProps,
  type MarkdownEditorVariant,
  type MarkdownCompletionItem,
  type MarkdownCompletionKind,
  type MarkdownCompletionProvider,
  type MarkdownUploadResult,
}
