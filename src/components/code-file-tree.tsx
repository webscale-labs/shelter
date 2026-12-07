"use client";

import GitMergeIcon from "@hugeicons/core-free-icons/GitMergeIcon";
import { HugeiconsIcon } from "@hugeicons/react";
import { navigate } from "@treatjs/client";
import * as React from "react";
import { browseFiles, type TreeEntry } from "$/reads";
import type * as FileIconModule from "@/components/file-icon";
import type { FileIconName } from "@/components/file-icons.generated";
import { errorMessage } from "@/components/problem";
import { codeHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

/** An entry of the tree with the names of its icons; `icon` is `null` for a conflict. */
export type TreeItem = { name: string; kind: TreeEntry["kind"]; icon: FileIconName | null; open: FileIconName | null };

/** A directory of the tree: its entries, or its failed read as a message. */
export type TreeDir = { items: TreeItem[]; truncated: boolean } | { failed: string };

/*
 * The icon table (about 470 KB) stays out of the page's bundle: the server renders the icons of
 * the directories it read, and a directory the reader opens later loads the table as its own chunk,
 * once.
 */
let iconModule: Promise<typeof FileIconModule> | null = null;
const loadIcons = () => (iconModule ??= import("@/components/file-icon"));

/** The `top` of the Code page's sticky header and sidebars (`top-3`). */
const STICKY_TOP = 12;

/** The directories above `file`, from the root (`""`). */
function ancestors(file: string): string[] {
  const parts = file.split("/").filter(Boolean);
  return parts.map((_, index) => parts.slice(0, index).join("/"));
}

/**
 * The file tree beside a file of the Code page. The directories above the file start open, and
 * every directory opens and closes in place: the first time, its entries are read at `read` (the
 * page's commit). Opened and closed directories stay so while files of the same commit are shown;
 * a newly shown file opens the directories above it.
 *
 * Files are plain links, so they open in a new tab. A plain click navigates without the runtime's
 * jump to the top: when the page was scrolled into the old file, it moves only so far that the new
 * one starts under its sticky header.
 *
 * `dirs` and `icons` come from the server: the directories it read and the icons of their
 * entries, by name.
 */
export function CodeFileTree({
  path,
  rev,
  read,
  current,
  search,
  dirs,
  icons,
}: {
  path: string;
  rev: string;
  read: string;
  current: string;
  search: string;
  dirs: Partial<Record<string, TreeDir>>;
  icons: Partial<Record<FileIconName, React.ReactNode>>;
}) {
  const [fetched, setFetched] = React.useState<Partial<Record<string, TreeDir | "loading">>>({});
  const [open, setOpen] = React.useState(() => new Set(ancestors(current)));
  const [module, setModule] = React.useState<typeof FileIconModule | null>(null);
  // Each page's server read covers only the directories above its file, so the tree keeps the
  // directories and icons of earlier pages: a directory opened then stays filled in.
  const [served, setServed] = React.useState({ current, from: dirs, dirs, icons });
  if (served.from !== dirs || served.current !== current) {
    setServed((previous) => ({
      current,
      from: dirs,
      dirs: { ...previous.dirs, ...dirs },
      icons: { ...previous.icons, ...icons },
    }));
    if (served.current !== current) setOpen((previous) => new Set([...previous, ...ancestors(current)]));
  }

  const dirOf = (dir: string): TreeDir | "loading" | undefined => dirs[dir] ?? served.dirs[dir] ?? fetched[dir];

  const toggle = (dir: string) => {
    setOpen((previous) => {
      const next = new Set(previous);
      if (!next.delete(dir)) next.add(dir);
      return next;
    });
    if (dirOf(dir) !== undefined) return;
    setFetched((previous) => ({ ...previous, [dir]: "loading" }));
    Promise.all([browseFiles(path, read, dir), loadIcons()]).then(
      ([view, icons]) => {
        setModule(() => icons);
        const items = (view.entries ?? []).map((entry) => {
          const names = icons.entryIcons(entry);
          return { name: entry.name, kind: entry.kind, icon: names?.icon ?? null, open: names?.open ?? null };
        });
        setFetched((previous) => ({ ...previous, [dir]: { items, truncated: view.entriesTruncated } }));
      },
      (error: unknown) => setFetched((previous) => ({ ...previous, [dir]: { failed: errorMessage(error) } })),
    );
  };

  const follow = (event: React.MouseEvent<HTMLAnchorElement>) => {
    if (event.defaultPrevented || event.button !== 0) return;
    if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    void navigate(event.currentTarget.href, { scroll: false }).then((committed) => {
      if (!committed) return;
      const content = document.querySelector('[data-slot="code-main"]')?.lastElementChild;
      if (!content) return;
      const top = content.getBoundingClientRect().top;
      if (top < STICKY_TOP) window.scrollTo({ top: window.scrollY + top - STICKY_TOP });
    });
  };

  const icon = (name: FileIconName | null) => {
    if (name === null) {
      return <HugeiconsIcon icon={GitMergeIcon} strokeWidth={1.8} className="size-4 shrink-0 text-conflict" />;
    }
    const rendered = icons[name] ?? served.icons[name];
    if (rendered !== undefined) return rendered;
    return module ? <module.FileIcon icon={name} /> : <span aria-hidden className="size-4 shrink-0" />;
  };

  const row = "flex w-full min-w-0 items-center gap-2 py-1 pe-3 text-start font-mono text-caption text-foreground hover:bg-secondary/50";
  const note = "py-1 pe-3 text-caption text-muted-foreground";

  const level = (dir: string, depth: number): React.ReactNode => {
    const listing = dirOf(dir);
    const indent = { paddingInlineStart: `${depth * 12 + 12}px` };
    if (listing === undefined) return null;
    if (listing === "loading") {
      return (
        <p className={note} style={indent}>
          Loading…
        </p>
      );
    }
    if ("failed" in listing) {
      return (
        <p className={note} style={indent}>
          Can't read this directory: {listing.failed}
        </p>
      );
    }
    const base = dir === "" ? "" : `${dir}/`;
    return (
      <>
        <ul role={depth === 0 ? "tree" : "group"} aria-label={depth === 0 ? "Files" : undefined}>
          {listing.items.map((item) => {
            const child = base + item.name;
            if (item.kind === "directory") {
              const expanded = open.has(child);
              return (
                <li key={item.name} role="treeitem" aria-expanded={expanded}>
                  <button type="button" className={row} style={indent} onClick={() => toggle(child)}>
                    {icon(expanded ? item.open : item.icon)}
                    <span className="min-w-0 truncate">{item.name}</span>
                  </button>
                  {expanded && level(child, depth + 1)}
                </li>
              );
            }
            const here = child === current;
            return (
              <li key={item.name} role="treeitem" aria-selected={here}>
                <a
                  href={codeHref(path, rev, child, search)}
                  aria-current={here ? "page" : undefined}
                  className={cn(row, here && "bg-accent-subtle text-accent hover:bg-accent-subtle")}
                  style={indent}
                  onClick={follow}
                >
                  {icon(item.icon)}
                  <span className="min-w-0 truncate">{item.name}</span>
                </a>
              </li>
            );
          })}
        </ul>
        {listing.truncated && (
          <p className={note} style={indent}>
            Showing the first {listing.items.length} entries.
          </p>
        )}
      </>
    );
  };

  return level("", 0);
}
