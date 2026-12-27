"use client";

import * as React from "react";
import { flushSync } from "react-dom";
import Cancel01Icon from "@hugeicons/core-free-icons/Cancel01Icon";
import Search01Icon from "@hugeicons/core-free-icons/Search01Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import type { WikiMatch, WikiSearchCoverage } from "$/wiki_search";

import { EmptyState } from "@/components/empty-state";
import { Problem } from "@/components/problem";
import { SearchHighlight } from "@/components/search-highlight";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { wikiHref } from "@/lib/project-route";

import { MAX_WIKI_QUERY, useWikiSearch } from "./use-wiki-search";
import { versionLabel } from "./version-label";
import { focusPage, pageHeading } from "./wiki-frame";

/** Most pages that the results list. */
const RESULTS = 30;

type Search = {
  text: string;
  /** Changes the text, and shows its results in place of the page `page`. */
  type: (text: string, page: string) => void;
  /** Whether the results show in place of the page `page`. */
  isOpen: (page: string) => boolean;
  /** Shows the results again, and moves the focus to the first one once they are there. */
  enter: (page: string) => void;
  entered: number;
  /** The focus has yet to move to the results. */
  awaited: React.RefObject<boolean>;
  /** Shows the page that is at `page` now, if the results were open for another one. */
  arrive: (page: string) => void;
  /** Closes the results. */
  close: () => void;
  field: React.RefObject<HTMLInputElement | null>;
  results: React.RefObject<HTMLUListElement | null>;
  /** Where the page `page` was scrolled to when the results took its place. */
  scroll: React.RefObject<{ page: string; top: number } | null>;
};

const SearchContext = React.createContext<Search | null>(null);

function useSearch(): Search {
  const search = React.useContext(SearchContext);
  if (search === null) throw new Error("the wiki's search renders inside a WikiSearchFrame");
  return search;
}

/**
 * What the results leave in the state of the history entry where they opened. The runtime keeps it
 * there, and gives each navigation an entry without it, also one to the same page. A refresh stays
 * in the entry.
 */
const MARK = "shelter.wiki-search";

/**
 * The search of a wiki, which stays from page to page. The results belong to the page that they
 * hide and to the visit of it: every navigation closes them, and the text stays in the field to go
 * back to them.
 */
export function WikiSearchFrame({ children }: { children: React.ReactNode }) {
  const [text, setText] = React.useState("");
  const [openOn, setOpenOn] = React.useState<string | null>(null);
  const [entered, setEntered] = React.useState(0);
  const field = React.useRef<HTMLInputElement>(null);
  const results = React.useRef<HTMLUListElement>(null);
  const scroll = React.useRef<{ page: string; top: number } | null>(null);
  const awaited = React.useRef(false);
  const mark = React.useRef({ count: 0, pathname: "" });
  // A link has closed the results, and its navigation has yet to commit.
  const following = React.useRef(false);

  // The page is still there to tell how far it is scrolled.
  const open = (page: string) => {
    if (openOn !== page) {
      scroll.current = { page, top: window.scrollY };
      mark.current = { count: mark.current.count + 1, pathname: location.pathname };
      history.replaceState({ ...history.state, [MARK]: mark.current.count }, "");
    }
    following.current = false;
    setOpenOn(page);
  };

  /** Shows the page behind the results, if a navigation led to it since they opened. */
  const settle = () => {
    if (location.pathname !== mark.current.pathname || history.state?.[MARK] === mark.current.count) return;
    if (following.current) {
      // The runtime has moved the focus to the body.
      following.current = false;
      focusPage();
    }
    if (openOn === null) return;
    scroll.current = null;
    flushSync(() => setOpenOn(null));
    // The runtime scrolled while the page was hidden.
    pageHeading()?.scrollIntoView();
    focusPage();
  };
  const latest = React.useRef(settle);
  React.useLayoutEffect(() => {
    latest.current = settle;
  });
  React.useEffect(() => {
    // Back and Forward between two places of one page render nothing.
    const onPopState = () => latest.current();
    window.addEventListener("popstate", onPopState);
    return () => window.removeEventListener("popstate", onPopState);
  }, []);

  const search: Search = {
    text,
    type: (text, page) => {
      setText(text);
      awaited.current = false;
      if (text.trim() === "") setOpenOn(null);
      else open(page);
    },
    isOpen: (page) => openOn === page,
    enter: (page) => {
      if (text.trim() === "") return;
      open(page);
      awaited.current = true;
      setEntered((entered) => entered + 1);
    },
    entered,
    awaited,
    arrive: (page) => {
      if (openOn !== null && openOn !== page) setOpenOn(null);
      // After the commit, when the entry of the page is there.
      else setTimeout(() => latest.current(), 0);
    },
    close: () => setOpenOn(null),
    field,
    results,
    scroll,
  };

  // A link to the page behind the results commits no other page. It has to show before the browser
  // scrolls to the heading of the link.
  const onClick = (event: React.MouseEvent) => {
    if (openOn === null || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    const link = event.target instanceof Element ? event.target.closest<HTMLAnchorElement>("a[href]") : null;
    if (link === null || link.origin !== location.origin || link.pathname !== location.pathname) return;
    scroll.current = null;
    link.blur();
    following.current = true;
    flushSync(() => setOpenOn(null));
    focusPage();
  };

  return (
    <SearchContext value={search}>
      <div className="contents" onClickCapture={onClick}>{children}</div>
    </SearchContext>
  );
}

/** Closes the results as the component mounts, which shows something else in their place. */
export function useCloseSearch() {
  const { close } = useSearch();
  React.useEffect(close, []);
}

/** The search field of the sidebar, beside the page `page`. */
export function WikiSearchField({ page }: { page: string }) {
  const { text, type, enter, isOpen, field, results } = useSearch();
  const id = React.useId();

  const clear = () => {
    type("", page);
    field.current?.focus();
  };

  return (
    <form
      role="search"
      aria-label="Wiki"
      className="relative"
      onSubmit={(event) => {
        event.preventDefault();
        enter(page);
      }}
    >
      <label htmlFor={id} className="sr-only">Search the pages of this version</label>
      <HugeiconsIcon icon={Search01Icon} strokeWidth={2} aria-hidden className="pointer-events-none absolute inset-y-0 start-2.5 my-auto size-4 text-muted-foreground" />
      {/* Below 16px, iOS zooms into a field that gets the focus. */}
      <Input
        ref={field}
        id={id}
        type="search"
        value={text}
        maxLength={MAX_WIKI_QUERY}
        placeholder="Search pages"
        autoComplete="off"
        autoCapitalize="none"
        spellCheck={false}
        enterKeyHint="search"
        className="h-9 ps-8 pe-9 max-md:h-10 max-md:text-body"
        onChange={(event) => type(event.target.value, page)}
        onKeyDown={(event) => {
          if (event.key === "Escape" && text !== "") {
            event.preventDefault();
            clear();
          } else if (event.key === "ArrowDown") {
            const first = isOpen(page) ? results.current?.querySelector("a") : null;
            if (first) {
              event.preventDefault();
              first.focus();
            }
          }
        }}
      />
      {text !== "" && (
        <Button type="button" variant="ghost" size="icon-sm" aria-label="Clear the search" className="absolute inset-y-0 end-1 my-auto" onClick={clear}>
          <HugeiconsIcon icon={Cancel01Icon} strokeWidth={2} />
        </Button>
      )}
    </form>
  );
}

/**
 * The page `page` of the project at `path`, or in its place the results of the search in `version`
 * of the wiki. `commit` is the one that the page shows.
 */
export function WikiSearchPane({
  path,
  version,
  commit,
  page,
  children,
}: {
  path: string;
  version: string;
  commit: string;
  page: string;
  children: React.ReactNode;
}) {
  const { text, isOpen, arrive, scroll } = useSearch();
  const open = isOpen(page);
  const top = React.useRef<HTMLDivElement>(null);

  // A navigation to the same page renders it again, as a refresh does.
  React.useEffect(() => arrive(page), [page, children]);
  React.useLayoutEffect(() => {
    if (open) {
      // The results start at the top, also when the reader was far down the page.
      if (top.current && top.current.getBoundingClientRect().top < 0) top.current.scrollIntoView();
    } else {
      // A newly shown page scrolls to its own place.
      if (scroll.current?.page === page) window.scrollTo(0, scroll.current.top);
      scroll.current = null;
    }
  }, [open]);

  return (
    <div ref={top} className="flex min-w-0 max-w-4xl flex-1 flex-col">
      {open && <Results path={path} version={version} commit={commit} text={text.trim()} page={page} />}
      <div className={open ? "hidden" : "contents"}>{children}</div>
    </div>
  );
}

function Results({ path, version, commit, text, page }: { path: string; version: string; commit: string; text: string; page: string }) {
  const { entered, awaited, field, results, type } = useSearch();
  const { last, searching, again } = useWikiSearch({ path, version, commit, text, limit: RESULTS, delay: 120 });
  const answer = last !== null && "answer" in last ? last.answer : null;

  React.useEffect(() => {
    if (searching || !awaited.current) return;
    awaited.current = false;
    results.current?.querySelector("a")?.focus();
  }, [searching, entered]);

  const onKeyDown = (event: React.KeyboardEvent<HTMLUListElement>) => {
    if (event.key === "Escape") {
      event.preventDefault();
      field.current?.focus();
      return;
    }
    if ((event.key !== "ArrowDown" && event.key !== "ArrowUp") || event.metaKey || event.ctrlKey || event.altKey || event.shiftKey) return;
    const links = Array.from(event.currentTarget.querySelectorAll("a"));
    const index = links.findIndex((link) => link === event.target);
    if (index < 0) return;
    event.preventDefault();
    if (event.key === "ArrowUp" && index === 0) field.current?.focus();
    else links[Math.min(links.length - 1, index + (event.key === "ArrowDown" ? 1 : -1))]?.focus();
  };

  return (
    <section aria-label="Search results" className="flex min-w-0 flex-col gap-4">
      <p role="status" className="text-caption wrap-anywhere text-muted-foreground">
        {searching && answer === null ? "Searching…" : answer !== null && summary(answer.total, answer.matches.length, versionLabel(answer.version), isCut(answer.coverage))}
      </p>
      {last !== null && "failed" in last && !searching && <Problem message={last.failed} />}
      {answer !== null && isCut(answer.coverage) && <CutShort coverage={answer.coverage} searching={searching} onAgain={again} />}
      {answer !== null && answer.total === 0 && !searching && (
        <EmptyState
          title="No page matches"
          action={
            <Button
              variant="secondary"
              onClick={() => {
                type("", page);
                field.current?.focus();
              }}
            >
              Clear the search
            </Button>
          }
        >
          {answer.version.commit === null
            ? "This version can’t be read any more."
            : (
              <>
                No {isCut(answer.coverage) && "searched "}page of {versionLabel(answer.version)} has {/\s/.test(text) ? "all of the words" : "the word"}{" "}
                <span className="font-mono wrap-anywhere">{text}</span>. Words match from their start.
              </>
            )}
        </EmptyState>
      )}
      {answer !== null && answer.matches.length > 0 && (
        <ul ref={results} onKeyDown={onKeyDown} className="flex min-w-0 flex-col divide-y rounded-md border">
          {answer.matches.map((match) => <Result key={match.path} href={wikiHref(path, version, match.path, match.heading?.anchor)} match={match} />)}
        </ul>
      )}
      {answer !== null && answer.coverage.unreadable > 0 && (
        <p className="text-caption text-muted-foreground">
          {answer.coverage.unreadable === 1 ? "1 page was" : `${answer.coverage.unreadable} pages were`} searched by name only, because of a conflict, or a file that isn’t text, is too large, or takes too long to read.
        </p>
      )}
    </section>
  );
}

function Result({ href, match }: { href: string; match: WikiMatch }) {
  const id = React.useId();
  return (
    <li className="relative flex min-w-0 flex-col gap-1 px-4 py-3 outline-ring -outline-offset-2 first:rounded-t-md last:rounded-b-md hover:bg-secondary/40 has-[a:focus-visible]:bg-secondary/40 has-[a:focus-visible]:outline-2">
      <a href={href} aria-describedby={id} className="min-w-0 text-label outline-hidden wrap-anywhere after:absolute after:inset-0">
        <span className="font-semibold"><SearchHighlight parts={match.title} /></span>
        {match.heading !== null && (
          <>
            <span aria-hidden className="text-muted-foreground"> › </span>
            <span className="sr-only">, section </span>
            <SearchHighlight parts={match.heading.text} />
          </>
        )}
      </a>
      <p id={id} className="flex min-w-0 flex-col gap-1 text-caption wrap-anywhere text-muted-foreground">
        {match.path !== "" && <span className="font-mono">{match.path}</span>}
        {match.text.length > 0 && <span className="line-clamp-3"><SearchHighlight parts={match.text} /></span>}
      </p>
    </li>
  );
}

function summary(total: number, shown: number, version: string, cut: boolean): string {
  const count = total === 0 ? "No page matches" : total === 1 ? "1 page matches" : shown < total ? `The best ${shown} of ${total} matching pages` : `${total} pages match`;
  return `${count} in ${version}${cut ? ", but not all of it was searched" : ""}`;
}

function isCut(coverage: WikiSearchCoverage): boolean {
  return coverage.limit !== null || coverage.more;
}

/** What a search covered that a limit cut short. */
function CutShort({ coverage, searching, onAgain }: { coverage: WikiSearchCoverage; searching: boolean; onAgain: () => void }) {
  const { pages, unreadable, unread, more, limit } = coverage;
  const listed = pages + unreadable + unread;
  return (
    // The status above says it to a screen reader, without interrupting the typing.
    <Alert tone="warning" role="note">
      <AlertTitle>Not all of this wiki was searched</AlertTitle>
      <AlertDescription>
        {limit !== null && (
          <p>
            {limit === "size" ? "Its pages are too large together." : "Reading it took too long."} The text of {pages} {pages === 1 ? "page" : "pages"} was searched, and {unread} more only by name.
          </p>
        )}
        {more && <p>It has more than {listed} pages. The others were not searched.</p>}
        {limit === "time" && (
          <Button variant="secondary" size="sm" className="mt-2" disabled={searching} status={searching ? "loading" : undefined} onClick={onAgain}>
            Search more pages
          </Button>
        )}
      </AlertDescription>
    </Alert>
  );
}
