import { personalProposals, type PersonalProposal, type ProposalWorklistTab } from "$/personal_proposals";
import { SearchArea } from "@/components/shell/command-palette";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { projectHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";
import type { PageProps } from "./$types";

const tabs = { mine: "Mine", reviewing: "Reviewing", merged: "Merged" } as const;
const states = { draft: "Draft", open: "Open", merged: "Merged", closed: "Closed" } as const;

function tabHref(tab: ProposalWorklistTab, offset = 0) {
  const params = new URLSearchParams();
  if (tab !== "mine") params.set("tab", tab);
  if (offset) params.set("offset", String(offset));
  return params.size ? `/proposals?${params}` : "/proposals";
}

export default async function PersonalProposalsPage({ request: { searchParams } }: PageProps) {
  const selected = searchParams.get("tab");
  const tab = selected === "reviewing" || selected === "merged" ? selected : "mine";
  const offset = Math.min(2147483647, Math.max(0, Number.parseInt(searchParams.get("offset") ?? "0", 10) || 0));
  const { rows, reviewingPreview, counts, previousOffset, nextOffset } = await personalProposals(tab, offset);
  return (
    <>
      <SearchArea />
      <section aria-label="Your proposals" className="flex min-w-0 flex-col gap-4 md:gap-5">
        <h1 className="font-display text-[24px]/[32px] md:text-[32px]/[40px]">Your proposals</h1>
        <nav aria-label="Proposal views" className="flex w-fit max-w-full items-center gap-1 rounded-md bg-secondary p-1">
          {(Object.keys(tabs) as ProposalWorklistTab[]).map((view) => (
            <a key={view} href={tabHref(view)} aria-current={view === tab ? "page" : undefined} className={cn(
              "flex min-w-0 items-center gap-1.5 whitespace-nowrap rounded-sm border border-transparent px-2 py-1.5 text-caption focus-ring hover:text-foreground sm:px-3 md:py-2 md:text-body",
              view === tab ? "border-border bg-background text-foreground" : "text-muted-foreground",
            )}>
              {tabs[view]} <span className="rounded-full bg-secondary px-1.5 text-label tabular-nums">{counts[view]}</span>
            </a>
          ))}
        </nav>
        {rows.length > 0 ? <ProposalRows rows={rows} showAuthor={tab === "reviewing"} /> : (
          <Card>
            <Empty><EmptyHeader><EmptyTitle>No proposals</EmptyTitle><EmptyDescription>{offset ? "There are no proposals on this page." : tab === "mine" ? "Your open proposals and drafts will appear here." : tab === "reviewing" ? "Open proposals you’ve reviewed will appear here." : "Your merged proposals will appear here."}</EmptyDescription></EmptyHeader></Empty>
          </Card>
        )}
        {(previousOffset !== null || nextOffset !== null) && (
          <nav aria-label="Proposal pages" className="flex justify-end gap-2">
            {previousOffset !== null && <Button variant="secondary" size="sm" render={<a href={tabHref(tab, previousOffset)} />}>Previous</Button>}
            {nextOffset !== null && <Button variant="secondary" size="sm" render={<a href={tabHref(tab, nextOffset)} />}>Next</Button>}
          </nav>
        )}
        {reviewingPreview.length > 0 && (
          <section aria-labelledby="reviewing-proposals" className="flex min-w-0 flex-col gap-2">
            <h2 id="reviewing-proposals" className="text-caption font-bold tracking-wide text-muted-foreground uppercase">Reviewing</h2>
            <ProposalRows rows={reviewingPreview} showAuthor />
          </section>
        )}
      </section>
    </>
  );
}

function ProposalRows({ rows, showAuthor }: { rows: PersonalProposal[]; showAuthor: boolean }) {
  return (
    <Card className="min-w-0 gap-0 overflow-hidden p-0">
      <ul className="divide-y divide-border">
        {rows.map((row) => (
          <li key={`${row.path}#${row.number}`}>
            <a href={projectHref(row.path, "/proposals/[number]", { number: row.number })} className="flex min-w-0 items-start gap-2 px-3 py-3.5 focus-ring hover:bg-secondary/40 md:items-center md:gap-3.5 md:px-4">
              <span className="shrink-0 text-caption font-bold text-muted-foreground tabular-nums">#{row.number}</span>
              <div className="min-w-0 flex-1 space-y-0.5">
                <p className="wrap-break-word text-body font-bold">{row.title}</p>
                <p className="wrap-break-word text-caption text-muted-foreground">
                  {row.path}{showAuthor ? ` · by ${row.author}` : row.source ? ` · ${row.source} → ${row.target}` : ` · → ${row.target}`}
                </p>
              </div>
              <div className="flex shrink-0 flex-col-reverse items-end gap-1 md:flex-row md:items-center md:gap-2">
                {row.revision !== null && <Badge size="sm" tone="neutral">v{row.revision}</Badge>}
                <Badge size="sm" tone={row.state === "merged" ? "success" : row.state === "open" ? "accent" : "neutral"}>{states[row.state]}</Badge>
              </div>
            </a>
          </li>
        ))}
      </ul>
    </Card>
  );
}
