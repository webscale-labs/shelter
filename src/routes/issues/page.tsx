import { assignedIssues, type AssignedIssue, type AssignedIssueQuery } from "$/assigned_issues";
import { IssueVote } from "@/components/project-issue-controls";
import { SearchArea } from "@/components/shell/command-palette";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { projectHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";
import { AssignmentFilters } from "./filters";
import type { PageProps } from "./$types";

const base = "/issues";

export default async function AssignedIssuesPage({ request: { searchParams } }: PageProps) {
  const selectedSort = searchParams.get("sort");
  const query: AssignedIssueQuery = {
    state: searchParams.get("state") === "closed" ? "closed" : "open",
    project: searchParams.get("project") ?? "",
    sort: selectedSort === "newest" || selectedSort === "oldest" ? selectedSort : "votes",
    offset: Math.min(2147483647, Math.max(0, Number.parseInt(searchParams.get("offset") ?? "0", 10) || 0)),
  };
  const page = await assignedIssues(query);
  const href = (change: Partial<AssignedIssueQuery>) => {
    const { state, project, sort, offset } = { ...query, ...change };
    const params = new URLSearchParams();
    if (state === "closed") params.set("state", state);
    if (project) params.set("project", project);
    if (sort !== "votes") params.set("sort", sort);
    if (offset > 0) params.set("offset", String(offset));
    return params.size ? `${base}?${params}` : base;
  };

  return (
    <>
      <SearchArea />
      <section aria-label="Assigned issues" className="flex min-w-0 flex-col gap-4 md:gap-5">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <nav aria-label="Issue state" className="inline-flex w-fit gap-1 rounded-md bg-secondary p-0.5">
            {(["open", "closed"] as const).map((state) => {
              const active = query.state === state;
              return (
                <Button key={state} size="sm" variant="ghost"
                  className={cn("h-9 gap-1.5 rounded-sm border border-transparent px-2.5 md:h-7", active && "border-border bg-background hover:bg-background")}
                  render={<a aria-current={active ? "page" : undefined} href={href({ state, offset: 0 })} />}>
                  {state === "open" ? "Open" : "Closed"}
                  <span className="text-caption text-muted-foreground">{page[state]}</span>
                </Button>
              );
            })}
          </nav>
          <AssignmentFilters key={href({})} base={base} query={query} projects={page.projects} />
        </div>

        {page.issues.length ? (
          <Card size="sm" className="gap-0 overflow-hidden rounded-md p-0">
            <ul className="divide-y divide-border">
              {page.issues.map((item) => <AssignmentRow key={`${item.path}#${item.number}`} item={item} />)}
            </ul>
          </Card>
        ) : (
          <Empty className="border border-dashed border-border bg-card">
            <EmptyHeader>
              <EmptyTitle>No {query.state} assigned issues</EmptyTitle>
              <EmptyDescription>{query.offset ? "There are no more results." : query.project ? "No issues in this project match the selected state." : "Issues assigned to you will appear here."}</EmptyDescription>
            </EmptyHeader>
            {query.project && <Button size="sm" variant="secondary" render={<a href={href({ project: "", offset: 0 })} />}>All projects</Button>}
          </Empty>
        )}
        {(page.previousOffset != null || page.nextOffset != null) && (
          <nav aria-label="Issue pages" className="flex justify-end gap-2">
            {page.previousOffset != null && <Button size="sm" variant="secondary" render={<a href={href({ offset: page.previousOffset })} />}>Previous</Button>}
            {page.nextOffset != null && <Button size="sm" variant="secondary" render={<a href={href({ offset: page.nextOffset })} />}>Next</Button>}
          </nav>
        )}
      </section>
    </>
  );
}

function AssignmentRow({ item }: { item: AssignedIssue }) {
  const proposalStatus = item.openProposals > 0
    ? item.openProposals === 1 ? "1 active linked proposal" : `${item.openProposals} active linked proposals`
    : item.mergedProposals === 1 ? "1 merged linked proposal"
      : item.mergedProposals > 1 ? `${item.mergedProposals} merged linked proposals` : null;
  return (
    <li className="relative flex items-start gap-3 px-3 py-3 hover:bg-secondary/40 md:items-center md:px-3.5">
      <div className="relative z-10 shrink-0">
        <IssueVote path={item.path} item={item} formKey="assigned"
          className="[&_button]:h-[46px] [&_button]:w-[42px]" />
      </div>
      <div className="flex min-w-0 flex-1 flex-col gap-0.5 md:flex-row md:items-center md:gap-3">
        <div className="min-w-0 flex-1">
          <a href={projectHref(item.path, "/issues/[number]", { number: String(item.number) })}
            className="block font-semibold leading-snug [overflow-wrap:anywhere] after:absolute after:inset-0 focus-visible:after:ring-2 focus-visible:after:ring-inset focus-visible:after:ring-ring">
            {item.title}
          </a>
          <p className="text-caption text-muted-foreground [overflow-wrap:anywhere]">
            {item.path} #{item.number}{item.issueType ? ` · ${item.issueType}` : ""}
          </p>
        </div>
        {proposalStatus && <p className="text-caption">{proposalStatus}</p>}
      </div>
    </li>
  );
}
