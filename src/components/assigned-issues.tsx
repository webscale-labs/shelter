import { assignedIssues, type AssignedIssue, type AssignedIssueQuery } from "$/assigned_issues";
import { EmptyState } from "@/components/empty-state";
import { IssueStateNav } from "@/components/issue-lists";
import { PageLinks } from "@/components/page-links";
import { AssignmentFilters, IssueVote } from "@/components/project-issue-controls";
import { SearchArea } from "@/components/shell/command-palette";
import { siteLinks } from "@/components/shell/links";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { plural } from "@/lib/format";
import { pageOffset, projectHref, type SearchParams, withSearch } from "@/lib/project-route";

const base = siteLinks.assignedIssues;

/** The issues assigned to the viewer across projects, filtered and paged by `searchParams`. */
export async function AssignedIssues({ searchParams }: { searchParams: SearchParams }) {
  const selectedSort = searchParams.get("sort");
  const query: AssignedIssueQuery = {
    state: searchParams.get("state") === "closed" ? "closed" : "open",
    project: searchParams.get("project") ?? "",
    sort: selectedSort === "newest" || selectedSort === "oldest" ? selectedSort : "votes",
    offset: pageOffset(searchParams),
  };
  const page = await assignedIssues(query);
  const href = (change: Partial<AssignedIssueQuery>) => {
    const { state, project, sort, offset } = { ...query, ...change };
    const params = new URLSearchParams();
    if (state === "closed") params.set("state", state);
    if (project) params.set("project", project);
    if (sort !== "votes") params.set("sort", sort);
    if (offset > 0) params.set("offset", String(offset));
    return withSearch(base, params);
  };

  return (
    <>
      <SearchArea />
      <section aria-label="Assigned issues" className="flex min-w-0 flex-col gap-4 md:gap-5">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <IssueStateNav active={query.state} open={page.open} closed={page.closed} href={(state) => href({ state, offset: 0 })} />
          <AssignmentFilters base={base} query={query} projects={page.projects} />
        </div>

        {page.issues.length ? (
          <Card size="sm" className="gap-0 overflow-hidden rounded-md p-0">
            <ul className="divide-y divide-border">
              {page.issues.map((item) => <AssignmentRow key={`${item.path}#${item.number}`} item={item} />)}
            </ul>
          </Card>
        ) : (
          <EmptyState
            title={`No ${query.state} assigned issues`}
            action={query.project && <Button size="sm" variant="secondary" render={<a href={href({ project: "", offset: 0 })} />}>All projects</Button>}
          >
            {query.offset ? "There are no more results." : query.project ? "No issues in this project match the selected state." : "Issues assigned to you will appear here."}
          </EmptyState>
        )}
        <PageLinks
          label="Issue pages"
          className="justify-end"
          previous={page.previousOffset != null ? href({ offset: page.previousOffset }) : null}
          next={page.nextOffset != null ? href({ offset: page.nextOffset }) : null}
        />
      </section>
    </>
  );
}

function AssignmentRow({ item }: { item: AssignedIssue }) {
  const proposalStatus = item.openProposals > 0
    ? `${item.openProposals} active linked ${plural(item.openProposals, "proposal")}`
    : item.mergedProposals > 0 ? `${item.mergedProposals} merged linked ${plural(item.mergedProposals, "proposal")}` : null;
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
