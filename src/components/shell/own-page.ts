"use client";

import * as React from "react";
import type { ShellViewer } from "$/viewer";

import { refreshInPlace } from "@/components/prefetch";

/*
 * Some pages of a public project are one document for everybody, which the server renders without
 * knowing the reader (`src/server/page_cache.rs`). A browser that is signed in shows it at once, and
 * then loads its own version of the page, which React puts in its place.
 *
 * The cookie `shelter-account` says before the first paint which of the two a browser waits for: the
 * document sets `data-account` on `<html>` from it (`src/routes/layout.tsx`), and the `account:`
 * variant shows what suits. It only says that this browser signed in, so nothing trusts it. The
 * server sets and clears it with the session, and this file corrects it.
 */

const HINT = "shelter-account";

/** How long to wait before each new try to load the own page, in milliseconds. */
const RETRIES = [1000, 4000];

function remember() {
  document.documentElement.dataset.account = "";
  document.cookie = `${HINT}=1; Path=/; Max-Age=31536000; SameSite=Lax`;
}

/** Makes the page a visitor's, as nobody is signed in any more. */
export function forgetAccount() {
  delete document.documentElement.dataset.account;
  document.cookie = `${HINT}=; Path=/; Max-Age=0; SameSite=Lax`;
}

/** The document that loaded its own page last, in the `sessionStorage` of the tab. */
const LAST = "shelter.own-page";

/** How long the same document may not load its own page again, in milliseconds. */
const PAUSE = 10_000;

/**
 * Whether this document may load its own page. The runtime loads the document again when it can't
 * render one, so this keeps a page that fails from doing that without end.
 */
function mayLoad(): boolean {
  try {
    const { url, at } = JSON.parse(sessionStorage.getItem(LAST) ?? "{}") as { url?: string; at?: number };
    if (url === location.href && at !== undefined && Date.now() - at < PAUSE) return false;
    sessionStorage.setItem(LAST, JSON.stringify({ url: location.href, at: Date.now() }));
    return true;
  } catch {
    // Without a storage, nothing would stop it.
    return false;
  }
}

/** Loads the page of the user who is signed in, if the server rendered it for `viewer` `null`. */
export function useOwnPage(viewer: ShellViewer | null) {
  const visiting = viewer === null;
  const latest = React.useRef(visiting);
  React.useLayoutEffect(() => {
    latest.current = visiting;
  });
  React.useEffect(() => {
    if (!visiting) {
      remember();
      // It worked, so the next load of the same document may do it again.
      try {
        sessionStorage.removeItem(LAST);
      } catch {
        // Then `mayLoad` says no.
      }
      return;
    }
    if (document.documentElement.dataset.account === undefined) return;
    // Offers to sign in, but keeps the cookie: the next page tries again.
    const giveUp = () => delete document.documentElement.dataset.account;
    if (!mayLoad()) {
      giveUp();
      return;
    }
    let timer: number | undefined;
    const stop = new AbortController();
    const load = async (retries: readonly number[]) => {
      const loaded = await refreshInPlace(stop.signal);
      if (stop.signal.aborted || !latest.current) return;
      const [wait, ...rest] = retries;
      // The own page has no viewer either, so the session has ended.
      if (loaded) forgetAccount();
      else if (wait !== undefined) timer = window.setTimeout(() => void load(rest), wait);
      else giveUp();
    };
    void load(RETRIES);
    return () => {
      stop.abort();
      window.clearTimeout(timer);
    };
  }, [visiting]);
}
