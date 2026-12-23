import ArrowRight01Icon from "@hugeicons/core-free-icons/ArrowRight01Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { projectIssues, type IssueLabel, type IssueQuery, type IssueSummary, type IssueTemplate } from "$/issues";
import { visitorUser } from "$/auth";
import { projectLiveStamp } from "$/live";
import { LiveRefresh } from "@/components/live-refresh";
import { EmptyState } from "@/components/empty-state";
import { IssueStateNav } from "@/components/issue-lists";
import { PageLinks } from "@/components/page-links";
import { IssueFilters, IssueVote } from "@/components/project-issue-controls";
import { SearchArea } from "@/components/shell/command-palette";
import { WithAccount } from "@/components/shell/visiting";
import { SearchHighlight } from "@/components/search-highlight";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { plural } from "@/lib/format";
import { pageOffset, projectHref, type SearchParams } from "@/lib/project-route";

const PAGE_SIZE = 25;

/**
 * The issues of the project at `path`. The new-issue routes also render a dialog over the list.
 * Keep its client reference in those routes so Vite doesn't group it with the list's controls.
 */
export async function ProjectIssues({ path, searchParams, renderDialog }: {
  path: string;
  searchParams: SearchParams;
  renderDialog?: (templates: IssueTemplate[], back: string) => React.ReactNode;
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
    labels: searchParams.getAll("label").filter(Boolean),
    author: searchParams.get("author") ?? "",
    sort,
    offset: pageOffset(searchParams),
  };
  const filtered = Boolean(query.search || query.labels.length || query.author);
  const base = projectHref(path, "/issues");
  const params = (change: Partial<IssueQuery> = {}) => {
    const { state, search, labels, author, sort, offset } = { ...query, ...change };
    const queryParams = new URLSearchParams();
    if (state === "closed") queryParams.set("state", state);
    if (search) queryParams.set("q", search);
    for (const label of labels) queryParams.append("label", label);
    if (author) queryParams.set("author", author);
    if (sort !== defaultSort(search)) queryParams.set("sort", sort);
    if (offset > 0) queryParams.set("offset", String(offset));
    return queryParams.size ? `?${queryParams}` : "";
  };
  // A visitor reads whole lists: a page for each search and set of labels would have no end.
  const visiting = (await visitorUser()) === null;
  const [page, live] = await Promise.all([projectIssues(path, query), visiting ? null : projectLiveStamp.reactive(path)]);
  const newHref = (template: string) => `${projectHref(path, "/issues/new/[template]", { template })}${params()}`;
  return (
    <section aria-label="Project issues" className="flex min-w-0 flex-col gap-5">
      {live && <LiveRefresh seed={live} />}
      <WithAccount otherwise={<SearchArea />}>
        <SearchArea list={{
          noun: "issues",
          base,
          value: query.search,
          fields: { state: query.state === "closed" ? "closed" : "", label: query.labels, author: query.author, sort: selectedSort === sort ? sort : "" },
          placeholder: "Filter issues by text, label:, author:, or votes:>10…",
          maxLength: 128,
        }} />
      </WithAccount>

      <div className="grid grid-cols-1 gap-3 md:grid-cols-3">
        {page.templates.map((template) => <StarterCard key={template.key} template={template} href={newHref(template.key)} />)}
      </div>

      <div className="flex flex-wrap items-center justify-between gap-3">
        <IssueStateNav
          active={query.state}
          open={page.open}
          closed={page.closed}
          href={(state) => `${base}${params({ state, offset: 0 })}`}
        />
        <WithAccount>
          <IssueFilters key={base} base={base} query={query} labels={page.labels} authors={page.authors} />
        </WithAccount>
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
            <EmptyState
              title={filtered ? "No matching issues" : `No ${query.state} issues`}
              action={filtered && (
                <Button size="sm" variant="secondary" render={<a href={`${base}${params({ search: "", labels: [], author: "", offset: 0 })}`} />}>Clear filters</Button>
              )}
            >
              {filtered ? "Try a different search or clear your filters." : "Choose an issue type above to start a conversation."}
            </EmptyState>
          )}
          <PageLinks
            label="Issue pages"
            previous={query.offset > 0 ? `${base}${params({ offset: Math.max(0, query.offset - PAGE_SIZE) })}` : null}
            next={page.more ? `${base}${params({ offset: query.offset + PAGE_SIZE })}` : null}
          />
        </div>
        <aside className="flex min-w-0 flex-col gap-3">
          <Card size="sm" className="gap-2 p-4">
            <h2 className="font-semibold">Upvote, don’t “+1”</h2>
            <p className="text-caption text-muted-foreground">Press ▲ on issues that affect you. Maintainers sort by votes, so skip “me too” replies.</p>
            <div className="flex flex-wrap gap-x-4 gap-y-1 text-caption text-muted-foreground">
              <span><Badge tone="outline" size="sm" aria-hidden>▲</Badge> Not voted</span>
              <span><Badge tone="accent" size="sm" aria-hidden>▲</Badge> You voted</span>
            </div>
          </Card>
          <Card size="sm" className="gap-2 p-4">
            <h2 className="font-semibold">Labels</h2>
            {page.labels.length ? (
              <ul className="flex flex-col gap-1">
                {page.labels.map((label) => {
                  const selected = query.labels.includes(label.name);
                  const labels = selected ? query.labels.filter((name) => name !== label.name) : visiting ? [label.name] : [...query.labels, label.name];
                  return (
                  <li key={label.name}>
                    <a href={`${base}${params({ labels, offset: 0 })}`}
                      aria-current={selected ? "true" : undefined}
                      className="-mx-1.5 flex items-center justify-between gap-3 rounded-sm px-1.5 py-1 focus-ring hover:bg-secondary/60 aria-[current=true]:bg-secondary">
                      <LabelBadge label={label} /><span className="font-mono text-caption text-muted-foreground">{label.count}</span>
                    </a>
                  </li>
                  );
                })}
              </ul>
            ) : <p className="text-caption text-muted-foreground">No labels yet.</p>}
          </Card>
        </aside>
      </div>
      {renderDialog?.(page.templates, `${base}${params()}`)}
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

function IssueRow({ path, item }: { path: string; item: IssueSummary }) {
  const href = projectHref(path, "/issues/[number]", { number: item.number });
  return (
    <li className="relative flex min-w-0 items-center gap-4 px-4 py-3.5 hover:bg-secondary/40 has-[[data-list-row]:focus-visible]:bg-secondary/40">
      <div className="relative z-10 shrink-0">
        <IssueVote path={path} item={item} />
      </div>
      <div className="flex min-w-0 flex-1 flex-col gap-1">
        <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
          <a href={href} data-list-row className="min-w-0 break-words text-label font-semibold after:absolute after:inset-0 hover:underline">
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
          <span className="font-mono">#{item.number}</span> · opened <Time value={item.createdAt} format="date" /> by {item.author}
          {item.linkedProposals > 0 && ` · linked to ${item.linkedProposals} ${plural(item.linkedProposals, "proposal")}`}
        </p>
      </div>
      <a href={`${href}#discussion`} className="relative z-10 max-sm:hidden shrink-0 text-caption text-muted-foreground hover:underline">
        {item.replies === 0 ? "No replies" : `${item.replies} ${plural(item.replies, "reply", "replies")}`}
      </a>
    </li>
  );
}

