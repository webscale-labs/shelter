"use client"

import * as React from "react"
import { createPortal } from "react-dom"
import ArrowDown01Icon from "@hugeicons/core-free-icons/ArrowDown01Icon"
import File01Icon from "@hugeicons/core-free-icons/File01Icon"
import LockKeyIcon from "@hugeicons/core-free-icons/LockKeyIcon"
import MoreHorizontalIcon from "@hugeicons/core-free-icons/MoreHorizontalIcon"
import type { FileTreeOptions } from "@pierre/trees"
import {
  FileTree as TreesFileTree,
  useFileTree as useTreesFileTree,
  type FileTreeProps as TreesFileTreeProps,
} from "@pierre/trees/react"

import { Highlight } from "@/components/ui/highlight"
import { cn, durationMs } from "@/lib/utils"

type IconData = readonly (readonly [string, { readonly [key: string]: string | number }])[]

/* Turns a HugeIcons glyph into a sprite <symbol> so the tree's shadow DOM can use it. */
function hugeiconSymbol(id: string, icon: IconData) {
  const shapes = icon
    .map(([tag, attrs]) => {
      const rendered = Object.entries(attrs)
        .filter(([name]) => name !== "key")
        .map(([name, value]) => {
          const attr = name.replace(/[A-Z]/g, (letter) => `-${letter.toLowerCase()}`)
          return `${attr}="${attr === "stroke-width" ? 2 : value}"`
        })
        .join(" ")
      return `<${tag} ${rendered} />`
    })
    .join("")
  return `<symbol id="${id}" viewBox="0 0 24 24" fill="none">${shapes}</symbol>`
}

const SPRITE_SHEET = `<svg aria-hidden="true" width="0" height="0">${[
  hugeiconSymbol("file-tree-icon-chevron", ArrowDown01Icon),
  hugeiconSymbol("file-tree-icon-file", File01Icon),
  hugeiconSymbol("file-tree-icon-lock", LockKeyIcon),
  hugeiconSymbol("file-tree-icon-ellipsis", MoreHorizontalIcon),
  `<symbol id="file-tree-icon-dot" viewBox="0 0 6 6"><circle cx="3" cy="3" r="3" fill="currentColor" /></symbol>`,
].join("")}</svg>`

/*
 * The tree renders inside a shadow root, so Tailwind can't reach its rows. Rows give up their
 * own hover fill to the shared Highlight box. The box is portaled into the scrolling list, which
 * keeps one coordinate frame while the virtualized row window shifts inside it.
 */
const DOGWOMAN_CSS = `
  @media (prefers-reduced-motion: no-preference) {
    *, *::before, *::after, *::placeholder {
      transition-property: var(--theme-color-properties);
      transition-duration: var(--theme-color-duration);
      transition-timing-function: var(--ease-out);
      transition-delay: var(--theme-color-delay);
    }
    [data-item-section="spacing-item"], [data-truncate-marker] {
      transition-property: opacity, var(--theme-color-properties);
      transition-duration: revert-layer;
      transition-timing-function: revert-layer;
    }
    [data-type="context-menu-trigger"] {
      transition-duration: revert-layer;
      transition-timing-function: revert-layer;
    }
  }
  [data-file-tree-virtualized-list="true"] { isolation: isolate; }
  [data-file-tree-virtualized-sticky="true"] [data-type="item"]:not([data-file-tree-sticky-row="true"]),
  [data-file-tree-virtualized-sticky="true"] [data-type="item"]:not([data-file-tree-sticky-row="true"]):hover {
    background-color: transparent;
  }
  [data-file-tree-virtualized-sticky="true"] [data-type="item"][data-row-motion="cover"] {
    background-color: var(--trees-bg);
  }
  [data-file-tree-virtualized-sticky="true"] [data-type="item"][data-item-selected="true"] {
    background-color: var(--trees-selected-bg);
  }
  [data-type="item"][data-item-selected="true"] { font-weight: var(--trees-font-weight-semibold); }
  [data-row-motion="toggle"] [data-icon-name="file-tree-icon-chevron"] {
    transition-property: transform, var(--theme-color-properties);
    transition-duration: var(--duration-base);
    transition-timing-function: cubic-bezier(0, 0, 0.2, 1);
  }
  [data-slot="file-tree-ghosts"] {
    position: absolute;
    inset: 0;
    z-index: -1;
    pointer-events: none;
  }
  [data-slot="file-tree-ghosts"] > [data-type="item"] {
    position: absolute;
    left: 0;
    right: 0;
  }
  [data-slot="highlight"] {
    position: absolute;
    top: 0;
    left: 0;
    z-index: -1;
    pointer-events: none;
    border-radius: var(--trees-border-radius);
    background-color: var(--secondary);
    transition-property: transform, width, height, opacity, var(--theme-color-properties);
    transition-duration: var(--duration-slow);
    transition-timing-function: cubic-bezier(0.23, 1, 0.32, 1);
  }
  [data-slot="highlight"][data-instant="true"] {
    transition-property: opacity, var(--theme-color-properties);
    transition-duration: var(--duration-fast);
  }
  @media (prefers-reduced-motion: reduce) {
    *, *::before, *::after, *::placeholder {
      transition-property: opacity !important;
    }
  }
`

/* Dogwoman tokens mapped onto the tree's CSS variables. */
const DOGWOMAN_VARIABLES = {
  colorScheme: "light",
  "--trees-accent-override": "var(--accent)",
  "--trees-fg-override": "var(--foreground)",
  "--trees-fg-muted-override": "var(--muted-foreground)",
  "--trees-bg-override": "var(--card)",
  "--trees-bg-muted-override": "var(--secondary)",
  "--trees-border-color-override": "var(--border)",
  "--trees-indent-guide-bg-override": "var(--border)",
  "--trees-border-radius-override": "var(--radius-sm)",
  "--trees-font-family-override": "var(--font-mono)",
  "--trees-font-size-override": "var(--text-label)",
  "--trees-font-weight-semibold-override": "700",
  "--trees-focus-ring-color-override": "var(--ring)",
  "--trees-focus-ring-width-override": "2px",
  "--trees-focus-ring-offset-override": "-2px",
  "--trees-selected-bg-override": "var(--secondary-hover)",
  "--trees-selected-fg-override": "var(--foreground)",
  "--trees-selected-focused-border-color-override": "var(--ring)",
  "--trees-search-bg-override": "var(--background)",
  "--trees-search-fg-override": "var(--foreground)",
  "--trees-search-font-weight-override": "400",
  "--trees-input-bg-override": "var(--background)",
  "--trees-scrollbar-thumb-override": "var(--border)",
  "--trees-status-added-override": "var(--success)",
  "--trees-status-untracked-override": "var(--success)",
  "--trees-status-deleted-override": "var(--destructive)",
  "--trees-status-modified-override": "color-mix(in oklab, var(--warning) 75%, var(--foreground))",
  "--trees-status-renamed-override": "var(--plum-500)",
  "--trees-status-ignored-override": "var(--disabled-foreground)",
  "--trees-file-icon-color": "var(--muted-foreground)",
} as React.CSSProperties

/**
 * `useFileTree` from @pierre/trees with Dogwoman defaults: 28px rows, HugeIcons glyphs and
 * the Dogwoman stylesheet. Pass your own `unsafeCSS` or `icons` to extend or replace them.
 */
function useFileTree({ unsafeCSS, icons, itemHeight = 28, ...options }: FileTreeOptions) {
  return useTreesFileTree({
    itemHeight,
    icons: icons ?? { set: "none", colored: false, spriteSheet: SPRITE_SHEET },
    unsafeCSS: DOGWOMAN_CSS + (unsafeCSS ?? ""),
    ...options,
  })
}

/* Finds the scrolling row list inside the tree's shadow root, and keeps finding it if it is replaced. */
function useRowList(model: TreesFileTreeProps["model"]) {
  const [rowList, setRowList] = React.useState<HTMLElement | null>(null)

  React.useEffect(() => {
    let observer: MutationObserver | null = null
    let frame = 0

    const attach = () => {
      const root = model.getFileTreeContainer()?.shadowRoot
      if (!root) {
        frame = requestAnimationFrame(attach)
        return
      }
      const sync = () => {
        setRowList(root.querySelector<HTMLElement>('[data-file-tree-virtualized-list="true"]'))
      }
      sync()
      observer = new MutationObserver(sync)
      observer.observe(root, { childList: true, subtree: true })
    }
    attach()

    return () => {
      cancelAnimationFrame(frame)
      observer?.disconnect()
    }
  }, [model])

  return rowList
}

/* Rows in the virtualized window, without the invisible row parked to keep focus. */
const FLOW_ROW_SELECTOR =
  '[data-file-tree-virtualized-sticky="true"] > [data-type="item"]:not([data-item-parked="true"])'

/* Matches Tree's collapsible: Tailwind's ease-out, the slow token to open and base to close. */
const MOTION_EASING = "cubic-bezier(0, 0, 0.2, 1)"

/*
 * Plays Tree's expand and collapse motion on the flat virtualized list. Rows below the folder
 * slide from their old place with an opaque fill, so they cover the folder's contents the way
 * Tree's collapsible clips them. Opened rows fade in under them; closed rows linger as fading
 * copies in the ghost layer.
 *
 * The model notifies before the tree re-renders, so the old rows are still in the DOM to measure
 * and copy. Only a single folder toggle animates; search and bulk changes apply at once.
 */
function useFolderMotion(
  model: TreesFileTreeProps["model"],
  rowList: HTMLElement | null,
  ghostLayerRef: React.RefObject<HTMLDivElement | null>
) {
  React.useEffect(() => {
    if (!rowList) return

    let renderedCount = model.getVisibleCount()
    let frame = 0
    let running: Animation[] = []
    let cleanups: Array<() => void> = []

    const rows = () => Array.from(rowList.querySelectorAll<HTMLElement>(FLOW_ROW_SELECTOR))

    const settle = () => {
      cancelAnimationFrame(frame)
      frame = 0
      for (const animation of running) animation.finish()
      for (const cleanup of cleanups) cleanup()
      running = []
      cleanups = []
    }

    const toggledFolder = (oldRows: HTMLElement[]) => {
      const toggled = oldRows.filter((row) => {
        const item = model.getItem(row.dataset.itemPath ?? "")
        return !!item && "isExpanded" in item && item.isExpanded() !== (row.getAttribute("aria-expanded") === "true")
      })
      return toggled.length === 1 ? toggled[0] : null
    }

    const unsubscribe = model.subscribe(() => {
      const before = renderedCount
      renderedCount = model.getVisibleCount()
      const change = renderedCount - before
      if (frame || change === 0 || model.isSearchOpen()) return
      if (window.matchMedia("(prefers-reduced-motion: reduce)").matches) return

      settle()
      const oldRows = rows()
      const folder = toggledFolder(oldRows)
      const path = folder?.dataset.itemPath
      if (!folder || !path) return

      const inside = (row: HTMLElement) => row.dataset.itemPath !== path && !!row.dataset.itemPath?.startsWith(path)
      const listTop = rowList.getBoundingClientRect().top
      const closing = oldRows.filter(inside).map((row) => ({ row, top: row.getBoundingClientRect().top - listTop }))

      folder.dataset.rowMotion = "toggle"
      cleanups.push(() => delete folder.dataset.rowMotion)

      frame = requestAnimationFrame(() => {
        frame = 0
        const options = {
          duration: durationMs(change > 0 ? "slow" : "base"),
          easing: MOTION_EASING,
        }
        const newRows = rows()
        const start = newRows.findIndex((row) => row.dataset.itemPath === path) + 1
        if (start === 0) return settle()
        let end = start
        while (end < newRows.length && inside(newRows[end])) end++

        for (const row of newRows.slice(end)) {
          row.dataset.rowMotion = "cover"
          cleanups.push(() => delete row.dataset.rowMotion)
          running.push(row.animate({ translate: [`0 ${-change * model.getItemHeight()}px`, "0 0"] }, options))
        }

        if (change > 0) {
          for (const row of newRows.slice(start, end)) running.push(row.animate({ opacity: [0, 1] }, options))
        } else if (ghostLayerRef.current) {
          for (const { row, top } of closing) {
            const ghost = row.cloneNode(true) as HTMLElement
            ghost.removeAttribute("id")
            ghost.style.top = `${top}px`
            ghostLayerRef.current.append(ghost)
            cleanups.push(() => ghost.remove())
            running.push(ghost.animate({ opacity: [1, 0] }, options))
          }
        }

        // A newer toggle settles this run itself and replaces `running`.
        const run = running
        Promise.all(run.map((animation) => animation.finished)).then(
          () => run === running && settle(),
          () => {}
        )
      })
    })

    return () => {
      unsubscribe()
      settle()
    }
  }, [model, rowList, ghostLayerRef])
}

/* The paths a change touched. A new `key` flashes them, so the same paths can flash again. */
type FileTreeFlash = {
  key: React.Key
  paths: readonly string[]
}

/*
 * Tints the rows of touched paths and fades the tint out, like Snippet's copy flash. A path
 * inside a collapsed folder flashes the folder's row instead. Only rows in the rendered window
 * flash, and the flash present at mount stays still.
 *
 * Flow rows are keyed by index, so a toggle above a flashing row can make it show another path.
 * That row drops its tint.
 */
function useRowFlash(
  model: TreesFileTreeProps["model"],
  rowList: HTMLElement | null,
  flash: FileTreeFlash | undefined
) {
  const key = flash?.key
  const pathsRef = React.useRef(flash?.paths)
  const shownKeyRef = React.useRef(key)

  React.useEffect(() => {
    pathsRef.current = flash?.paths
  })

  React.useEffect(() => {
    if (!rowList || key === undefined || key === shownKeyRef.current) return
    shownKeyRef.current = key

    const paths = pathsRef.current ?? []
    const frames = new Set<number>()
    let running: Array<{ row: HTMLElement; path: string; animation: Animation }> = []

    const touched = (row: HTMLElement, path: string) => {
      const collapsed = row.getAttribute("aria-expanded") === "false"
      return paths.some((touchedPath) => touchedPath === path || (collapsed && touchedPath.startsWith(path)))
    }

    const later = (callback: () => void) => {
      const frame = requestAnimationFrame(() => {
        frames.delete(frame)
        callback()
      })
      frames.add(frame)
    }

    // The tree re-renders after the change lands, so rows are read on the next frame.
    later(() => {
      const options = {
        duration: durationMs("flash"),
        easing: getComputedStyle(rowList).getPropertyValue("--ease-in").trim() || "ease-in",
      }
      for (const row of rowList.querySelectorAll<HTMLElement>(FLOW_ROW_SELECTOR)) {
        const path = row.dataset.itemPath
        if (!path || !touched(row, path)) continue
        const animation = row.animate([{ backgroundColor: "var(--flash)", offset: 0 }], options)
        running.push({ row, path, animation })
      }
    })

    const unsubscribe = model.subscribe(() =>
      later(() => {
        running = running.filter(({ row, path, animation }) => {
          if (row.dataset.itemPath === path) return true
          animation.cancel()
          return false
        })
      })
    )

    return () => {
      unsubscribe()
      for (const frame of frames) cancelAnimationFrame(frame)
      for (const { animation } of running) animation.cancel()
    }
  }, [model, rowList, key])
}

type FileTreeProps = TreesFileTreeProps & {
  flash?: FileTreeFlash
}

function FileTree({ className, style, model, flash, ...props }: FileTreeProps) {
  const rowList = useRowList(model)
  const ghostLayerRef = React.useRef<HTMLDivElement>(null)
  useFolderMotion(model, rowList, ghostLayerRef)
  useRowFlash(model, rowList, flash)

  return (
    <>
      <TreesFileTree
        data-slot="file-tree"
        model={model}
        // Paths read left to right like code, and @pierre/trees lays rows out and maps arrow keys
        // for left-to-right only, so the tree stays left-to-right inside right-to-left pages.
        dir="ltr"
        className={cn("block h-80 overflow-hidden rounded-md border bg-card", className)}
        style={{ ...DOGWOMAN_VARIABLES, ...style }}
        {...props}
      />
      {rowList &&
        createPortal(
          <>
            <Highlight itemSelector={FLOW_ROW_SELECTOR} />
            <div ref={ghostLayerRef} data-slot="file-tree-ghosts" aria-hidden inert />
          </>,
          rowList
        )}
    </>
  )
}

export { FileTree, useFileTree, type FileTreeFlash, type FileTreeProps }
