"use client";

import type { ProposalState } from "$/enums";
import { ListFilters, optionalFilterItems } from "@/components/list-filters";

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
  state: ProposalState;
  q: string;
  author: string;
  sort: string;
  ready: boolean;
  hasText: boolean;
  authors: string[];
}) {
  const filters = [
    { name: "ready", label: "Filter by merge readiness", value: ready ? "1" : "", items: [
      { value: "", label: "Any readiness" },
      { value: "1", label: "Ready to merge" },
    ] },
    { name: "author", label: "Filter by author", value: author, items: optionalFilterItems("Author", author, authors) },
    { name: "sort", label: "Sort proposals", value: sort, items: [
      ...(hasText ? [{ value: "relevance", label: "Sort: Relevance" }] : []),
      { value: "recent", label: "Sort: Recently updated" },
      { value: "oldest", label: "Sort: Oldest" },
    ] },
  ];
  return <ListFilters base={base} fields={{ state: state === "open" ? "" : state, q }} filters={filters} />;
}
