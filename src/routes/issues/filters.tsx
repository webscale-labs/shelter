"use client";

import type { AssignedIssueQuery } from "$/assigned_issues";
import { Button } from "@/components/ui/button";

const selectClass = "h-8 min-w-0 max-w-[6.5rem] rounded-sm border border-border bg-secondary px-2 text-caption text-foreground focus-ring md:max-w-52";

export function AssignmentFilters({ base, query, projects }: { base: string; query: AssignedIssueQuery; projects: string[] }) {
  return (
    <form action={base} method="get" onChange={(event) => event.currentTarget.requestSubmit()} className="flex min-w-0 gap-2">
      {query.state === "closed" && <input type="hidden" name="state" value="closed" />}
      <select name="project" aria-label="Filter by project" defaultValue={query.project} className={selectClass}>
        <option value="">Project</option>
        {query.project && !projects.includes(query.project) && <option>{query.project}</option>}
        {projects.map((project) => <option key={project}>{project}</option>)}
      </select>
      <select name="sort" aria-label="Sort assigned issues" defaultValue={query.sort} className={selectClass}>
        <option value="votes">Most votes</option>
        <option value="newest">Newest</option>
        <option value="oldest">Oldest</option>
      </select>
      <noscript><Button size="sm" type="submit" variant="secondary">Apply filters</Button></noscript>
    </form>
  );
}
