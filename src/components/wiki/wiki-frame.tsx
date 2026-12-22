"use client";

import * as React from "react";

import { parentDirs } from "@/lib/project-route";

type Frame = {
  /** Whether the folder at `dir` is open in the page tree while the page `current` is shown. */
  isOpen: (dir: string, current: string) => boolean;
  toggle: (dir: string, current: string) => void;
  /** Whether a phone shows the page tree above the page `current`. */
  treeShown: (current: string) => boolean;
  setTreeShown: (shown: boolean, current: string) => void;
  /** Records that the page `current` is shown now, as `view`. */
  arrive: (view: string, current: string) => void;
};

const FrameContext = React.createContext<Frame | null>(null);

export function useWikiFrame(): Frame {
  const frame = React.useContext(FrameContext);
  if (frame === null) throw new Error("the wiki's pages render inside a WikiFrame");
  return frame;
}

/** The folders above the page `current`, and the folder that it is the page of. */
function foldersOf(current: string): string[] {
  return [...parentDirs(current), current].filter((dir) => dir !== "");
}

/**
 * What stays from page to page of a wiki: the open folders of the page tree, and the focus. A
 * newly shown page opens the folders above it, and every folder stays as the reader left it.
 */
export function WikiFrame({ children }: { children: React.ReactNode }) {
  const [folders, setFolders] = React.useState<{ page: string | null; open: Partial<Record<string, boolean>> }>({
    page: null,
    open: {},
  });
  const [treePage, setTreePage] = React.useState<string | null>(null);
  const shownView = React.useRef<string | null>(null);

  const isOpen = (dir: string, current: string) =>
    (folders.page !== current && foldersOf(current).includes(dir)) || (folders.open[dir] ?? false);

  const settled = (current: string) =>
    folders.page === current
      ? folders.open
      : { ...folders.open, ...Object.fromEntries(foldersOf(current).map((dir) => [dir, true])) };

  const frame: Frame = {
    isOpen,
    toggle: (dir, current) =>
      setFolders({ page: current, open: { ...settled(current), [dir]: !isOpen(dir, current) } }),
    treeShown: (current) => treePage === current,
    setTreeShown: (shown, current) => setTreePage(shown ? current : null),
    arrive: (view, current) => {
      if (folders.page !== current) setFolders({ page: current, open: settled(current) });
      const previous = shownView.current;
      shownView.current = view;
      if (previous !== null && previous !== view) focusPage();
    },
  };
  return <FrameContext value={frame}>{children}</FrameContext>;
}

/**
 * Moves the focus from the body, where the runtime puts it after a navigation, to the new page, or
 * to the heading that the URL names. So the next tab key and a screen reader start at the text
 * instead of the project's header.
 */
export function focusPage() {
  // The runtime moves the focus right after this commit.
  setTimeout(() => {
    if (document.activeElement !== null && document.activeElement !== document.body) return;
    const target = pageHeading() ?? document.getElementById(WIKI_PAGE_ID);
    if (target === null) return;
    target.tabIndex = -1;
    target.focus({ preventScroll: true });
  }, 0);
}

/** The heading of the shown page that the URL names, if it names one. */
export function pageHeading(): HTMLElement | null {
  const heading = location.hash === "" ? null : document.getElementById(decodeHash(location.hash));
  return heading !== null && document.getElementById(WIKI_PAGE_ID)?.contains(heading) ? heading : null;
}

function decodeHash(hash: string): string {
  try {
    return decodeURIComponent(hash.slice(1));
  } catch {
    return hash.slice(1);
  }
}

/** The ID of the element with the shown page. */
export const WIKI_PAGE_ID = "wiki-page";

/** Tells the frame which page is shown: `view` with its version, `current` as its address. */
export function WikiArrival({ view, current }: { view: string; current: string }) {
  const { arrive } = useWikiFrame();
  // The frame changes with each render; only another page is an arrival.
  React.useEffect(() => arrive(view, current), [view, current]);
  return null;
}
