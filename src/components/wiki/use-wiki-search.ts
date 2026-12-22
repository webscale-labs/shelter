import * as React from "react";
import { type WikiSearch, searchWiki } from "$/wiki_search";

import { errorMessage } from "@/components/problem";

/** The longest query that the server takes. */
export const MAX_WIKI_QUERY = 128;

type Outcome = { key: string; answer: WikiSearch } | { key: string; failed: string };

/**
 * Searches `version` of the wiki of the project at `path` for `text` once the reader stops typing
 * for `delay` ms; `""` searches nothing. While `searching`, `last` is the outcome of the text
 * before. It searches again when `commit`, the one that the page shows, changes, and with `again`.
 */
export function useWikiSearch({
  path,
  version,
  commit = "",
  text,
  limit,
  delay,
}: {
  path: string;
  version: string;
  commit?: string;
  text: string;
  limit: number;
  delay: number;
}): { last: Outcome | null; searching: boolean; again: () => void } {
  const [last, setLast] = React.useState<Outcome | null>(null);
  const [round, setRound] = React.useState(0);
  const key = text === "" ? null : JSON.stringify([path, version, commit, text, limit, round]);

  React.useEffect(() => {
    if (key === null) {
      setLast(null);
      return;
    }
    let live = true;
    const timer = window.setTimeout(() => {
      void searchWiki(path, version, text, limit).then(
        (answer) => { if (live) setLast({ key, answer }); },
        (error: unknown) => { if (live) setLast({ key, failed: errorMessage(error) }); },
      );
    }, delay);
    return () => {
      live = false;
      window.clearTimeout(timer);
    };
  }, [key, delay]);

  return { last, searching: key !== null && last?.key !== key, again: () => setRound((round) => round + 1) };
}
