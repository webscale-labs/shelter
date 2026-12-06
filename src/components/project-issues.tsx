import ArrowRight01Icon from "@hugeicons/core-free-icons/ArrowRight01Icon";
import Search01Icon from "@hugeicons/core-free-icons/Search01Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { issueDetail, projectIssues, type IssueLabel, type IssueQuery, type IssueSummary, type IssueTemplate } from "$/issues";
import { ProjectIssueDetail } from "@/components/project-issue-detail";
import { CreateIssueDialog, IssueFilters, IssueVote } from "@/components/project-issue-controls";
import { SearchHighlight } from "@/components/search-highlight";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { Input } from "@/components/ui/input";
import { projectHref, scopedNumber } from "@/lib/project-route";

const PAGE_SIZE = 25;

/** One issue of the project at `path`, by its number `number` as the route gives it. */
export async function ProjectIssue({ path, number, notFound }: {
  path: string;
  number: string;
  notFound: () => React.ReactNode;
}) {
  const scoped = scopedNumber(number);
  if (scoped === null) return notFound();
  const detail = await issueDetail(path, scoped);
  return detail ? <ProjectIssueDetail path={path} detail={detail} /> : notFound();
}

/**
 * The issues of the project at `path`. With `create`, the dialog that creates one is open, on
 * the issue type `create.template` when given.
 */
export async function ProjectIssues({ path, searchParams, create }: {
  path: string;
  searchParams: { get(name: string): string | null };
  create?: { template?: string };
}) {
  const selectedSort = searchParams.get("sort");
  const search = (searchParams.get("q") ?? "").trim();
  const defaultSort = (text: string) => text ? "relevance" : "votes";
  const sort = selectedSort === "newest" || selectedSort === "oldest" || selectedSort === "replies" || selectedSort === "votes"
    ? selectedSort
    : defaultSort(search);
  const query: IssueQuery = {
    state: searchParams.get("state") === "closed" ? "closed" : "open",
    search,
    label: searchParams.get("label") ?? "",
    author: searchParams.get("author") ?? "",
    sort,
    offset: Math.min(2147483647, Math.max(0, Number.parseInt(searchParams.get("offset") ?? "0", 10) || 0)),
  };
  const base = projectHref(path, "/issues");
  const params = (change: Partial<IssueQuery> = {}) => {
    const { state, search, label, author, sort, offset } = { ...query, ...change };
    const queryParams = new URLSearchParams();
    if (state === "closed") queryParams.set("state", state);
    if (search) queryParams.set("q", search);
    if (label) queryParams.set("label", label);
    if (author) queryParams.set("author", author);
    if (sort !== defaultSort(search)) queryParams.set("sort", sort);
    if (offset > 0) queryParams.set("offset", String(offset));
    return queryParams.size ? `?${queryParams}` : "";
  };
  const page = await projectIssues(path, query);
  const newHref = (template: string) => `${projectHref(path, "/issues/new/[template]", { template })}${params()}`;
  return (
    <section aria-label="Project issues" className="flex min-w-0 flex-col gap-5">
      <form action={base} method="get" role="search" className="flex items-center gap-3 rounded-lg border bg-background px-4 py-2.5">
        <HugeiconsIcon aria-hidden icon={Search01Icon} strokeWidth={2} className="size-5 shrink-0 text-muted-foreground" />
        {query.state === "closed" && <input type="hidden" name="state" value="closed" />}
        {query.label && <input type="hidden" name="label" value={query.label} />}
        {query.author && <input type="hidden" name="author" value={query.author} />}
        {selectedSort === sort && <input type="hidden" name="sort" value={sort} />}
        <Input key={query.search} type="search" name="q" aria-label="Search issues" maxLength={128} defaultValue={query.search}
          placeholder="Search issues and filter by label:, author:, or votes:>10…"
          className="min-w-0 flex-1 border-transparent bg-transparent px-1" />
        <Button type="submit" variant="secondary" size="sm">Search</Button>
      </form>

      <div className="grid grid-cols-1 gap-3 md:grid-cols-3">
        {page.templates.map((template) => <StarterCard key={template.key} template={template} href={newHref(template.key)} />)}
      </div>

      <div className="flex flex-wrap items-center justify-between gap-3">
        <nav aria-label="Issue state" className="inline-flex w-fit gap-0.5 rounded-lg bg-secondary p-1">
          {[["open", "Open", page.open], ["closed", "Closed", page.closed]].map(([state, label, count]) => {
            const active = state === query.state;
            return <Button key={state} size="sm" variant={active ? "secondary" : "ghost"}
              className={active ? "bg-background shadow-sm" : undefined}
              render={<a aria-current={active ? "page" : undefined} href={`${base}${params({ state: state === "closed" ? "closed" : "open", offset: 0 })}`} />}>
              {label} <span className="font-mono text-caption text-muted-foreground">{count}</span>
            </Button>;
          })}
        </nav>
        <IssueFilters key={params()} base={base} query={query} labels={page.labels} authors={page.authors} />
      </div>

      <div className="grid min-w-0 items-start gap-4 lg:grid-cols-[minmax(0,1fr)_300px]">
        <div className="flex min-w-0 flex-col gap-3">
          {page.issues.length > 0 ? (
            <Card size="sm" className="gap-0 p-0">
              <ul className="divide-y divide-border">
                {page.issues.map((item) => <IssueRow key={item.number} path={path} item={item} />)}
              </ul>
            </Card>
          ) : (
            <Empty className="border border-dashed border-border bg-card">
              <EmptyHeader>
                <EmptyTitle>{query.search || query.label || query.author ? "No matching issues" : `No ${query.state} issues`}</EmptyTitle>
                <EmptyDescription>{query.search || query.label || query.author ? "Try a different search or clear your filters." : "Choose an issue type above to start a conversation."}</EmptyDescription>
              </EmptyHeader>
              {(query.search || query.label || query.author) && (
                <Button size="sm" variant="secondary" render={<a href={`${base}${params({ search: "", label: "", author: "", offset: 0 })}`} />}>Clear filters</Button>
              )}
            </Empty>
          )}
          {(query.offset > 0 || page.more) && (
            <nav aria-label="Issue pages" className="flex gap-2">
              {query.offset > 0 && <Button size="sm" variant="secondary" render={<a href={`${base}${params({ offset: Math.max(0, query.offset - PAGE_SIZE) })}`} />}>Previous</Button>}
              {page.more && <Button size="sm" variant="secondary" render={<a href={`${base}${params({ offset: query.offset + PAGE_SIZE })}`} />}>Next</Button>}
            </nav>
          )}
        </div>
        <aside className="flex min-w-0 flex-col gap-3">
          <Card size="sm" className="gap-2 p-4">
            <h2 className="font-semibold">Upvote, don’t “+1”</h2>
            <p className="text-caption text-muted-foreground">Press ▲ on issues that affect you. Maintainers sort by votes, so there’s no need to reply just to say “me too”. Replies stay for details that move the issue forward.</p>
            <div className="flex flex-wrap gap-x-4 gap-y-1 text-caption text-muted-foreground">
              <span><Badge tone="outline" size="sm" aria-hidden>▲</Badge> Not voted</span>
              <span><Badge tone="accent" size="sm" aria-hidden>▲</Badge> You voted</span>
            </div>
          </Card>
          <Card size="sm" className="gap-2 p-4">
            <h2 className="font-semibold">Labels</h2>
            {page.labels.length ? (
              <ul className="flex flex-col gap-1">
                {page.labels.map((label) => (
                  <li key={label.name}>
                    <a href={`${base}${params({ label: label.name === query.label ? "" : label.name, offset: 0 })}`}
                      aria-current={label.name === query.label ? "true" : undefined}
                      className="flex items-center justify-between gap-3 rounded-sm focus-ring hover:bg-secondary/60">
                      <LabelBadge label={label} /><span className="font-mono text-caption text-muted-foreground">{label.count}</span>
                    </a>
                  </li>
                ))}
              </ul>
            ) : <p className="text-caption text-muted-foreground">No labels yet.</p>}
          </Card>
        </aside>
      </div>
      {create && <CreateIssueDialog key={create.template ?? "new"} path={path} templates={page.templates} initial={create.template} back={`${base}${params()}`} />}
    </section>
  );
}

function StarterCard({ template, href }: { template: IssueTemplate; href: string }) {
  const mark = template.key === "bug" ? "!" : template.key === "question" ? "?" : "+";
  return (
    <a href={href} className="flex min-w-0 items-start gap-3 rounded-lg border bg-card p-4 focus-ring hover:border-primary/50 hover:bg-secondary/60">
      <span aria-hidden className="grid size-9 shrink-0 place-items-center rounded-md border bg-secondary font-display font-bold">{mark}</span>
      <span className="flex min-w-0 flex-1 flex-col gap-1">
        <span className="text-label font-semibold">{template.name}</span>
        <span className="text-caption text-muted-foreground">{template.description}</span>
      </span>
      <HugeiconsIcon aria-hidden className="mt-0.5 size-4 shrink-0 text-muted-foreground" icon={ArrowRight01Icon} />
    </a>
  );
}

function LabelBadge({ label }: { label: IssueLabel }) {
  return (
    <Badge size="sm" className="border-border font-normal">
      {/^[#][0-9a-f]{6}$/i.test(label.color) && <span aria-hidden className="size-1.5 rounded-full" style={{ backgroundColor: label.color }} />}
      {label.name}
    </Badge>
  );
}

function IssueDate({ value }: { value: string }) {
  return <time dateTime={value}>{new Intl.DateTimeFormat("en", { dateStyle: "medium", timeZone: "UTC" }).format(new Date(value))}</time>;
}

function IssueRow({ path, item }: { path: string; item: IssueSummary }) {
  const href = projectHref(path, "/issues/[number]", { number: item.number });
  return (
    <li className="flex min-w-0 items-center gap-4 px-4 py-3.5 hover:bg-secondary/40">
      <IssueVote path={path} item={item} />
      <div className="flex min-w-0 flex-1 flex-col gap-1">
        <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
          <a href={href} className="min-w-0 break-words text-label font-semibold hover:underline">
            {item.snippet?.title.some((part) => part.matched) ? <SearchHighlight parts={item.snippet.title} /> : item.title}
          </a>
          {item.labels.map((label) => <LabelBadge key={label.name} label={label} />)}
        </div>
        {item.snippet?.body.some((part) => part.matched) && (
          <p className="line-clamp-2 break-words text-caption text-muted-foreground">
            <SearchHighlight parts={item.snippet.body} />
          </p>
        )}
        <p className="text-caption text-muted-foreground">
          <span className="font-mono">#{item.number}</span> · opened <IssueDate value={item.createdAt} /> by {item.author}
          {item.linkedProposals > 0 && ` · linked to ${item.linkedProposals} ${item.linkedProposals === 1 ? "proposal" : "proposals"}`}
        </p>
      </div>
      <a href={`${href}#discussion`} className="max-sm:hidden shrink-0 text-caption text-muted-foreground hover:underline">
        {item.replies === 0 ? "No replies" : `${item.replies} ${item.replies === 1 ? "reply" : "replies"}`}
      </a>
    </li>
  );
}

