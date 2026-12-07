import { personalProposals, type PersonalProposal, type ProposalWorklistTab } from "$/personal_proposals";
import { EmptyState } from "@/components/empty-state";
import { PageLinks } from "@/components/page-links";
import { SearchArea } from "@/components/shell/command-palette";
import { siteLinks } from "@/components/shell/links";
import { SectionNav } from "@/components/shell/section-nav";
import { Badge } from "@/components/ui/badge";
import { Card } from "@/components/ui/card";
import { pageOffset, projectHref, type SearchParams, withSearch } from "@/lib/project-route";
import { PROPOSAL_STATES } from "@/lib/proposal-states";

const tabs = { mine: "Mine", reviewing: "Reviewing", merged: "Merged" } as const;

const emptyText = {
  mine: "Your open proposals and drafts will appear here.",
  reviewing: "Open proposals you’ve reviewed will appear here.",
  merged: "Your merged proposals will appear here.",
} satisfies Record<ProposalWorklistTab, string>;

function tabHref(tab: ProposalWorklistTab, offset = 0) {
  const params = new URLSearchParams();
  if (tab !== "mine") params.set("tab", tab);
  if (offset) params.set("offset", String(offset));
  return withSearch(siteLinks.proposals, params);
}

/** The viewer's proposals across projects, by the tab and page `searchParams` name. */
export async function PersonalProposals({ searchParams }: { searchParams: SearchParams }) {
  const selected = searchParams.get("tab");
  const tab = selected === "reviewing" || selected === "merged" ? selected : "mine";
  const offset = pageOffset(searchParams);
  const { rows, reviewingPreview, counts, previousOffset, nextOffset } = await personalProposals(tab, offset);
  return (
    <>
      <SearchArea />
      <section aria-label="Your proposals" className="flex min-w-0 flex-col gap-4 md:gap-5">
        <h1 className="font-display text-[24px]/[32px] md:text-[32px]/[40px]">Your proposals</h1>
        <SectionNav
          label="Proposal views"
          active={tab}
          size="lg"
          plainCounts
          className="max-sm:w-full"
          listClassName="max-sm:w-full"
          linkClassName="max-sm:grow max-sm:basis-0"
          items={(Object.keys(tabs) as ProposalWorklistTab[]).map((view) => ({
            id: view,
            label: tabs[view],
            href: tabHref(view),
            count: counts[view],
            countLabel: "proposals",
          }))}
        />
        {rows.length > 0 ? <ProposalRows rows={rows} showAuthor={tab === "reviewing"} /> : (
          <EmptyState title="No proposals">{offset ? "There are no proposals on this page." : emptyText[tab]}</EmptyState>
        )}
        <PageLinks
          label="Proposal pages"
          className="justify-end"
          previous={previousOffset !== null ? tabHref(tab, previousOffset) : null}
          next={nextOffset !== null ? tabHref(tab, nextOffset) : null}
        />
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
                <Badge size="sm" tone={PROPOSAL_STATES[row.state].tone}>{PROPOSAL_STATES[row.state].label}</Badge>
              </div>
            </a>
          </li>
        ))}
      </ul>
    </Card>
  );
}
