"use client";

/**
 * What a page with something unsaved puts between its reader and the next page. A `LeaveGuard`
 * component installs it, and covers links, the browser's Back and Forward, and closing the tab. Code
 * that opens another page asks here.
 */

type Guard = (leave: () => void) => void;

let guard: Guard | null = null;

/** Runs `leave`, which opens another page: at once, or after the reader agreed to lose their work. */
export function leavePage(leave: () => void) {
  if (guard === null) leave();
  else guard(leave);
}

/** Makes `leavePage` ask `next` until the result is called. */
export function installLeaveGuard(next: Guard): () => void {
  guard = next;
  return () => {
    if (guard === next) guard = null;
  };
}
