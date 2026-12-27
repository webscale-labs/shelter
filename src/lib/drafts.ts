"use client";

import * as React from "react";
import type { PageSource } from "$/wiki_edit";

/*
 * Unsaved text of wiki pages, kept in the `sessionStorage` of the tab. So it survives a reload, a
 * crash of the page, a session that ends, and a project that can't be read any more, and it is
 * offered again, never put back unasked.
 *
 * It doesn't outlive the tab, which asks before it closes. `localStorage` would keep the text of a
 * private project on a shared computer after a session that just ran out, and two tabs on one page
 * would have to agree on whose text it is.
 *
 * - Each edit has a draft of its own, under the key by which the server knows a second try. So a
 *   draft that was saved without an answer isn't saved twice, and an edit never replaces a draft
 *   that its user hasn't decided on.
 * - A draft belongs to a user. The page of another one deletes it.
 * - Signing out deletes the drafts of all tabs, after asking (`unsavedText`). The time of it is in
 *   `localStorage`, which tells the other tabs at once, and one that sleeps when it wakes up.
 * - Until those tabs load a page again they keep nothing, and say so. If signing out failed, or the
 *   same user signed in again, they hear that too, and keep the text that is still in their editors.
 */

/** The version of the page that an edit started from, or that its author has seen since. */
export type Base = {
  bookmark: string;
  /** The proposal that has this version; `null` for the bookmark's. */
  proposal: number | null;
  source: PageSource;
};

export type Draft = {
  /** The key of the edit. */
  key: string;
  user: string;
  /** The editor: the project, the version, and the address of the page, as its URL has them. */
  path: string;
  version: string;
  page: string;
  /** The name of the page for its reader. */
  title: string;
  base: Base;
  text: string;
  message: string;
  /** When it was kept, in milliseconds since the epoch. */
  at: number;
};

const PREFIX = "shelter.draft/";
const SIGNED_OUT = "shelter.signed-out";
/** Who is signed in after the last sign-out, or after one that failed, and since when. */
const SIGNED_IN = "shelter.signed-in";
/** The Web Lock that each tab with unsaved text shares. */
const LOCK = "shelter-unsaved";

/** The edits of this page that aren't saved, also when the storage doesn't take them. */
const unsaved = new Set<string>();
/** The editors on this page: the key of the edit, and the address of the editor. */
const editors = new Map<string, string>();
/** Someone signed out, so nothing is kept until the next page load, or until `viewer` is back. */
let signedOut = false;
/** Whose pages this tab shows, once it has shown one. */
let viewer: string | null = null;

/** Runs `work` on a storage that may be blocked or full. */
function attempt<T>(work: () => T, otherwise: T): T {
  try {
    return work();
  } catch {
    return otherwise;
  }
}

function storedKeys(): string[] {
  return attempt(() => Object.keys(sessionStorage).filter((name) => name.startsWith(PREFIX)), []);
}

function read(name: string): Draft | null {
  return attempt(() => JSON.parse(sessionStorage.getItem(name) ?? "null") as Draft | null, null);
}

function remove(name: string) {
  attempt(() => sessionStorage.removeItem(name), undefined);
}

const listeners = new Set<() => void>();
let shown: { user: string; drafts: Draft[] } | null = null;

function changed() {
  shown = null;
  settleLock();
  for (const listener of listeners) listener();
}

/** Holds the lock while this tab has unsaved text, so that signing out in another tab can ask. */
let releaseLock: (() => void) | null = null;
function settleLock() {
  const wanted = unsaved.size > 0 || storedKeys().length > 0;
  if (wanted === (releaseLock !== null)) return;
  if (!wanted) {
    releaseLock?.();
    releaseLock = null;
    return;
  }
  const held = new Promise<void>((resolve) => {
    releaseLock = resolve;
  });
  void navigator.locks?.request(LOCK, { mode: "shared" }, () => held).catch(() => {});
}

function clear() {
  unsaved.clear();
  for (const name of storedKeys()) remove(name);
  changed();
}

function signedOutAt(): number {
  return attempt(() => Number(localStorage.getItem(SIGNED_OUT)), 0);
}

/** The last sign-out before this page was loaded. */
const loadedAfter = typeof window === "undefined" ? 0 : signedOutAt();

/** Tells the other tabs that `viewer` is signed in. */
function tellSignedIn() {
  const now = JSON.stringify({ user: viewer, at: Date.now() });
  attempt(() => localStorage.setItem(SIGNED_IN, now), undefined);
}

/** This tab shows a page of `user`. The first one after a sign-out tells the tabs that are still open. */
function showsPageOf(user: string) {
  viewer = user;
  // A page from before the sign-out says nothing about now.
  if (signedOut || signedOutAt() !== loadedAfter) return;
  const told = attempt(() => (JSON.parse(localStorage.getItem(SIGNED_IN) ?? "null") as { at: number } | null)?.at ?? 0, 0);
  if (loadedAfter > told) tellSignedIn();
}

if (typeof window !== "undefined") {
  const at = loadedAfter;
  for (const name of storedKeys()) {
    const draft = read(name);
    if (draft === null || draft.at <= at) remove(name);
  }
  settleLock();
  window.addEventListener("storage", (event) => {
    const { key, newValue } = event;
    if (newValue === null) return;
    if (key === SIGNED_OUT) {
      signedOut = true;
      clear();
    } else if (key === SIGNED_IN && signedOut) {
      const user = attempt(() => (JSON.parse(newValue) as { user: string | null }).user, null);
      if (user === null || user !== viewer) return;
      signedOut = false;
      changed();
    }
  });
}

/**
 * Keeps `draft` in place of the one before with its key. `false` if the browser doesn't take it, or
 * after a sign-out.
 */
export function keepDraft(draft: Draft): boolean {
  if (signedOut) return false;
  const name = PREFIX + draft.key;
  const known = unsaved.has(draft.key);
  unsaved.add(draft.key);
  const kept = attempt(() => {
    sessionStorage.setItem(name, JSON.stringify(draft));
    return true;
  }, false);
  if (!known || !editors.has(draft.key)) changed();
  return kept;
}

/** Deletes the draft `key`: it is saved, or its user gave it up. */
export function dropDraft(key: string) {
  const name = PREFIX + key;
  const known = unsaved.delete(key);
  if (!known && attempt(() => sessionStorage.getItem(name), null) === null) return;
  remove(name);
  changed();
}

const addressOf = (editor: Pick<Draft, "path" | "version" | "page">) => JSON.stringify([editor.path, editor.version, editor.page]);

/** Tells that the edit `key` is open in the editor `at`, until the result is called. */
export function openEditor(key: string, at: Pick<Draft, "path" | "version" | "page">): () => void {
  editors.set(key, addressOf(at));
  changed();
  return () => {
    editors.delete(key);
    if (!storedKeys().includes(PREFIX + key)) unsaved.delete(key);
    changed();
  };
}

const NONE: Draft[] = [];

function draftsOf(user: string): Draft[] {
  if (shown?.user !== user) {
    const drafts = storedKeys().flatMap((name) => read(name) ?? []);
    shown = { user, drafts: drafts.filter((draft) => draft.user === user).sort((a, b) => b.at - a.at) };
  }
  return shown.drafts;
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/**
 * The drafts of `user` that no editor has open, newest first: those of the editor `at`, or those
 * of no editor on this page. Drafts of another user are deleted.
 */
export function useDrafts(user: string, at: Pick<Draft, "path" | "version" | "page"> | null): Draft[] {
  const drafts = React.useSyncExternalStore(subscribe, () => draftsOf(user), () => NONE);
  React.useEffect(() => {
    showsPageOf(user);
    const others = storedKeys().filter((name) => read(name)?.user !== user);
    for (const name of others) remove(name);
    if (others.length > 0) changed();
  }, [user]);
  const open = new Set(editors.values());
  return drafts.filter((draft) => !editors.has(draft.key) && (at === null ? !open.has(addressOf(draft)) : addressOf(draft) === addressOf(at)));
}

/** Whether this tab keeps drafts, which it doesn't after a sign-out. */
export function useKeepsDrafts(): boolean {
  return React.useSyncExternalStore(subscribe, () => !signedOut, () => true);
}

/** Whether this tab keeps a draft, of whomever. */
export function useAnyDraft(): boolean {
  return React.useSyncExternalStore(subscribe, () => storedKeys().length > 0, () => false);
}

/** Where there is unsaved text: in this tab, in another one of this browser, or nowhere. */
export async function unsavedText(): Promise<"here" | "elsewhere" | null> {
  if (unsaved.size > 0 || storedKeys().length > 0) return "here";
  const locks = await navigator.locks?.query().catch(() => null);
  return locks?.held?.some((lock) => lock.name === LOCK) ? "elsewhere" : null;
}

/** Deletes the drafts of every tab, which then keep none (see above): the user signs out. */
export function forgetDrafts() {
  signedOut = true;
  attempt(() => localStorage.setItem(SIGNED_OUT, String(Date.now())), undefined);
  clear();
}

/** Keeps drafts again in every tab, after signing out failed. */
export function stillSignedIn() {
  signedOut = false;
  tellSignedIn();
  changed();
}
