"use client";

import type { AssignedIssueQuery } from "$/assigned_issues";
import { ListFilters, optionalFilterItems } from "@/components/list-filters";

export function AssignmentFilters({ base, query, projects }: { base: string; query: AssignedIssueQuery; projects: string[] }) {
  const filters = [
    { name: "project", label: "Filter by project", value: query.project, items: optionalFilterItems("Project", query.project, projects) },
    { name: "sort", label: "Sort assigned issues", value: query.sort, items: [
      { value: "votes", label: "Sort: Most votes" },
      { value: "newest", label: "Sort: Newest" },
      { value: "oldest", label: "Sort: Oldest" },
    ] },
  ];
  return <ListFilters base={base} fields={{ state: query.state === "closed" ? "closed" : "" }} filters={filters} />;
}
