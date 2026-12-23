/**
 * Prefetch of project section pages: their Flight output is fetched while the browser is idle,
 * buffered, and served to the next client navigation of that page, which then renders at once.
 *
 * Treat's client navigation requests `flightUrl(url, buildId())` and renders the Flight stream it
 * answers (DR-55, DR-65). A page's Flight response is `Cache-Control: private, no-store`, or
 * `max-age=0` for a visitor, so the HTTP cache of the browser never answers a navigation; this buffer does. It is keyed by the page URL without
 * its build parameter, and each entry answers one navigation: a later navigation of the same
 * page prefetches it again on idle.
 *
 * The buffered output can be older than the project: a page shows as it was when prefetched, and
 * then `refresh()` renders the same URL again as soon as the navigation commits (DR-55). The
 * second render is cheap, because reads of a project are memoized by its operation. A refresh
 * fetches with `cache: "no-cache"`, which this buffer never answers.
 */

import { refresh } from "@treatjs/client";

/** The query parameter of a Flight request, with the build ID (DR-65). */
const BUILD_PARAMETER = "treat-build";
/** The global of the build ID, which the HTML output of each page sets (DR-55). */
const BUILD_KEY = Symbol.for("treat.build");
/** The content type of Flight output. */
const FLIGHT_TYPE = "text/x-component";
/** How long a prefetched page answers a navigation, in milliseconds. */
const LIFE_MS = 20_000;
/** The most pages the buffer keeps. */
const PAGES = 8;

/** The prefetched Flight answer of one page. */
interface Buffered {
  at: number;
  status: number;
  statusText: string;
  headers: [string, string][];
  body: ArrayBuffer;
}

const buffered = new Map<string, Buffered>();
/** The answer that the next refresh of its page gets (`refreshFrom`). */
let fresh: { page: string; answer: Buffered } | null = null;
/** The page whose buffered answer a navigation took, until that navigation commits. */
let pending: { page: string; at: number } | null = null;
/** The pages the mounted shell wants filled: refilled after a served navigation commits. */
let targets: readonly string[] = [];
let installed = false;

/** The build ID of the page, as `buildId` of `@treatjs/client/generated` gives it (DR-55). */
function buildId(): string | null {
  const id: unknown = Reflect.get(globalThis, BUILD_KEY);
  return typeof id === "string" ? id : null;
}

/**
 * `url` without its fragment, with each `+` of the path spelled `%2B` as `href` spells it: a typed
 * address may hold either spelling of one page.
 */
function canonicalUrl(url: URL): string {
  url.hash = "";
  url.pathname = url.pathname.replaceAll("+", "%2B");
  return url.href;
}

/** The same-origin page URL of `url`, without its fragment; `""` for another origin or a bad URL. */
function pageUrl(url: string | URL): string {
  let parsed: URL;
  try {
    parsed = new URL(url, location.href);
  } catch {
    return "";
  }
  if (parsed.origin !== location.origin) return "";
  return canonicalUrl(parsed);
}

/** The page that the Flight request `url` asks for, if it asks for the Flight output of this build. */
function flightPage(url: string): string | null {
  let parsed: URL;
  try {
    parsed = new URL(url, location.href);
  } catch {
    return null;
  }
  if (parsed.searchParams.get(BUILD_PARAMETER) !== buildId()) return null;
  parsed.searchParams.delete(BUILD_PARAMETER);
  return canonicalUrl(parsed);
}

/** The Flight request URL of the page `page`. */
function flightUrl(page: string): string {
  const flight = new URL(page);
  flight.searchParams.append(BUILD_PARAMETER, buildId() ?? "");
  return flight.href;
}

/** Drops the entries past their life or beyond the buffer's size. */
function prune(now: number) {
  for (const [page, entry] of buffered) {
    if (now - entry.at >= LIFE_MS) buffered.delete(page);
  }
  while (buffered.size > PAGES) {
    const oldest = [...buffered].reduce((a, b) => (a[1].at <= b[1].at ? a : b));
    buffered.delete(oldest[0]);
  }
}

/** The buffered answer of `page`, consumed so that it answers one navigation only. */
function take(page: string, now: number): Buffered | null {
  const entry = buffered.get(page);
  buffered.delete(page);
  return entry !== undefined && now - entry.at < LIFE_MS ? entry : null;
}

/**
 * Counts the commit of a navigation that took a buffered page: the runtime changes the history
 * entry to the page URL when its render commits (DR-55), so a `pushState` or `replaceState` of
 * that URL is that commit. The page then refreshes to its current output, and the pages the
 * shell wants fill again, because this navigation consumed one and the operation may have moved.
 */
function committed(url: unknown) {
  if (pending === null) return;
  // A navigation that gives up after taking a page leaves the pending page behind.
  if (Date.now() - pending.at >= LIFE_MS) {
    pending = null;
    return;
  }
  if (typeof url !== "string" || pageUrl(url) !== pending.page) return;
  const page = pending.page;
  pending = null;
  // The render commits inside its transition: let it commit before the refresh starts.
  setTimeout(() => {
    if (pageUrl(location.href) === page) void refresh();
    void prefetchAll(targets, new AbortController().signal);
  }, 0);
}

function responseOf({ body, status, statusText, headers }: Buffered): Response {
  return new Response(body, { status, statusText, headers });
}

/** Patches `fetch` and the history writes once, for the life of the document. */
function install() {
  if (installed) return;
  installed = true;

  const fetchBase = globalThis.fetch.bind(globalThis);
  globalThis.fetch = (input: RequestInfo | URL, init?: RequestInit) => {
    const method = (init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase();
    if (method !== "GET") return fetchBase(input, init);
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const page = flightPage(url);
    if (page === null) return fetchBase(input, init);
    if (init?.cache === "no-cache") {
      if (fresh?.page !== page) return fetchBase(input, init);
      const { answer } = fresh;
      fresh = null;
      return Promise.resolve(responseOf(answer));
    }
    const entry = take(page, Date.now());
    if (entry === null) return fetchBase(input, init);
    pending = { page, at: entry.at };
    return Promise.resolve(responseOf(entry));
  };

  // The runtime also rewrites the current entry to keep its scroll position and entry identity,
  // with `""` as the URL; those writes name no page, so `committed` passes them.
  const pushState = history.pushState.bind(history);
  history.pushState = (data: unknown, unused: string, url?: string | URL | null) => {
    pushState(data, unused, url);
    committed(url);
  };
  const replaceState = history.replaceState.bind(history);
  history.replaceState = (data: unknown, unused: string, url?: string | URL | null) => {
    replaceState(data, unused, url);
    committed(url);
  };
}

/** Fetches the Flight output of the pages `urls` while the browser is idle, and buffers it. */
export function prefetchPages(urls: readonly string[]): () => void {
  targets = urls.filter((url) => pageUrl(url) !== "");
  install();
  const stop = new AbortController();
  const run = () => void prefetchAll(targets, stop.signal);
  const idle = globalThis.requestIdleCallback;
  if (typeof idle === "function") idle(run, { timeout: 2_000 });
  else setTimeout(run, 800);
  return () => stop.abort();
}

async function prefetchAll(urls: readonly string[], signal: AbortSignal) {
  if (document.visibilityState !== "visible") return;
  const here = pageUrl(location.href);
  const queue = urls.filter((url) => pageUrl(url) !== here);
  // Two requests at a time: the server renders one page per request, and the reads a page
  // shares with the page on screen are already memoized.
  const worker = async () => {
    for (let url = queue.shift(); url !== undefined; url = queue.shift()) {
      if (signal.aborted) return;
      await prefetchOne(url, signal);
    }
  };
  await Promise.all([worker(), worker()]);
}

async function prefetchOne(url: string, signal: AbortSignal) {
  const page = pageUrl(url);
  if (page === "" || buffered.has(page)) return;
  try {
    const answer = await read(page, { signal, cache: "default" });
    if (answer === null || answer.status !== 200 || signal.aborted) return;
    buffered.set(page, answer);
    prune(answer.at);
  } catch {
    // A canceled or failed prefetch leaves the page to its navigation.
  }
}

/** The complete Flight output of `page`; `null` for an answer without one, such as a redirect. */
async function read(page: string, init: RequestInit): Promise<Buffered | null> {
  const response = await fetch(flightUrl(page), { redirect: "manual", ...init });
  const media = response.headers.get("content-type") ?? "";
  if (!media.startsWith(FLIGHT_TYPE)) return null;
  const body = await response.arrayBuffer();
  const { status, statusText } = response;
  return { at: Date.now(), status, statusText, headers: [...response.headers], body };
}

/**
 * Refreshes the page, but only once its new output is here, and tells whether it did. `refresh`
 * alone loads the document again when the request fails, or when it runs before the runtime is
 * ready. This leaves the page as it is.
 */
export async function refreshInPlace(signal: AbortSignal): Promise<boolean> {
  install();
  const page = pageUrl(location.href);
  try {
    // `no-store` gets past the browser's cache, and past `fresh` of the `fetch` above.
    const answer = await read(page, { signal, cache: "no-store" });
    // A project can be gone by now, which its not-found page says.
    if (answer === null || (answer.status !== 200 && answer.status !== 404)) return false;
    if (signal.aborted || pageUrl(location.href) !== page) return false;
    fresh = { page, answer };
    return await refresh();
  } catch {
    return false;
  } finally {
    fresh = null;
  }
}
