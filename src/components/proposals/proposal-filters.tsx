"use client";

import { Button } from "@/components/ui/button";

const selectClass = "h-8 max-w-full rounded-md border border-border bg-background px-2 text-caption text-foreground focus-ring";

/**
 * The proposal list's filter selects. A server component cannot pass an event handler through
 * RSC, so the change-to-submit behavior lives here; the form itself is a plain GET form.
 */
export function ProposalFilters({
  base,
  state,
  q,
  author,
  sort,
  ready,
  hasText,
  authors,
}: {
  base: string;
  state: string;
  q: string;
  author: string;
  sort: string;
  ready: boolean;
  hasText: boolean;
  authors: string[];
}) {
  return (
    <form action={base} method="get" className="flex flex-wrap items-center gap-2">
      {state !== "open" && <input type="hidden" name="state" value={state} />}
      {q && <input type="hidden" name="q" value={q} />}
      <select name="ready" aria-label="Filter by merge readiness" defaultValue={ready ? "1" : ""}
        className={selectClass} onChange={(event) => event.currentTarget.form?.requestSubmit()}>
        <option value="">Any readiness</option>
        <option value="1">Ready to merge</option>
      </select>
      <select
        name="author"
        aria-label="Filter by author"
        defaultValue={author}
        className={selectClass}
        onChange={(event) => event.currentTarget.form?.requestSubmit()}
      >
        <option value="">Author</option>
        {author && !authors.includes(author) && <option>{author}</option>}
        {authors.map((name) => <option key={name}>{name}</option>)}
      </select>
      <select
        name="sort"
        aria-label="Sort proposals"
        defaultValue={sort}
        className={selectClass}
        onChange={(event) => event.currentTarget.form?.requestSubmit()}
      >
        {hasText && <option value="relevance">Sort: Relevance</option>}
        <option value="recent">Sort: Recently updated</option>
        <option value="oldest">Sort: Oldest</option>
      </select>
      <noscript><Button size="sm" type="submit" variant="secondary">Apply filters</Button></noscript>
    </form>
  );
}
