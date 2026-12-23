"use client";

import * as React from "react";
import { type ShellViewer, pageViewer } from "$/viewer";

/*
 * Whose page this is. The Overview of a public project is one page for everybody, which the server
 * renders without knowing the reader (`src/server/page_cache.rs`). So a page without a viewer is
 * either a visitor's, or one whose viewer the browser has yet to load.
 *
 * The cookie `shelter-account` tells the two apart before the first paint: the document sets
 * `data-account` on `<html>` from it (`src/routes/layout.tsx`), and the `account:` variant shows what
 * suits. It only says that this browser signed in, so nothing trusts it. The server sets and clears
 * it with the session, and this file corrects it.
 */

const HINT = "shelter-account";

/** How long to wait before each new try to load the viewer, in milliseconds. */
const RETRIES = [1000, 4000];

type Account = {
  viewer: ShellViewer;
  /** The project that `canMaintain` is about. */
  path: string | null;
  canMaintain: boolean;
};

let account: Account | null = null;
const listeners = new Set<() => void>();

function set(next: Account | null) {
  account = next;
  for (const listener of listeners) listener();
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => void listeners.delete(listener);
}

function remember() {
  document.documentElement.dataset.account = "";
  document.cookie = `${HINT}=1; Path=/; Max-Age=31536000; SameSite=Lax`;
}

/** Makes this page a visitor's, as nobody is signed in any more. */
export function forgetAccount() {
  delete document.documentElement.dataset.account;
  document.cookie = `${HINT}=; Path=/; Max-Age=0; SameSite=Lax`;
  set(null);
}

/**
 * The viewer of the page, and whether they maintain the project at `path`. `rendered` is the viewer
 * whom the server rendered the page for. Without one, this is who is signed in, once that is known.
 */
export function useAccount(rendered: ShellViewer | null, path: string | null, canMaintain: boolean): { viewer: ShellViewer | null; canMaintain: boolean } {
  const known = React.useSyncExternalStore(subscribe, () => account, () => null);

  React.useEffect(() => {
    if (rendered !== null) {
      remember();
      set({ viewer: rendered, path, canMaintain });
      return;
    }
    if (document.documentElement.dataset.account === undefined) return;
    let timer: number | undefined;
    let gone = false;
    const load = async (retries: readonly number[]) => {
      try {
        const loaded = await pageViewer(path);
        if (gone) return;
        if (loaded === null) forgetAccount();
        else set({ ...loaded, path });
      } catch {
        if (gone) return;
        const [wait, ...rest] = retries;
        if (wait !== undefined) timer = window.setTimeout(() => void load(rest), wait);
        // Offers to sign in, but keeps the cookie: the next page tries again.
        else if (account === null) delete document.documentElement.dataset.account;
      }
    };
    void load(RETRIES);
    return () => {
      gone = true;
      window.clearTimeout(timer);
    };
  }, [rendered, path, canMaintain]);

  if (rendered !== null) return { viewer: rendered, canMaintain };
  if (known === null) return { viewer: null, canMaintain };
  return { viewer: known.viewer, canMaintain: known.path === path ? known.canMaintain : canMaintain };
}
