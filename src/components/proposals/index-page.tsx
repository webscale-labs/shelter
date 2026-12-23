import { visitorUser } from "$/auth";
import { projectRefs } from "$/reads";
import { projectProposals, proposalIndex, proposalPreview } from "$/proposals/rpc";
import type { ProposalSummary } from "$/proposals/dto";
import { projectLiveStamp } from "$/live";
import { LiveRefresh } from "@/components/live-refresh";
import { EmptyState } from "@/components/empty-state";
import { PageLinks } from "@/components/page-links";
import { settle } from "@/components/problem";
import { NewProposalForm } from "@/components/proposals/new-proposal-form";
import { ProposalFilters } from "@/components/proposals/proposal-filters";
import { SearchHighlight } from "@/components/search-highlight";
import { SearchArea } from "@/components/shell/command-palette";
import { SectionNav } from "@/components/shell/section-nav";
import { OutlineBar } from "@/components/shell/outline";
import { WithAccount } from "@/components/shell/visiting";
import { BackLink } from "@/components/text-links";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { CopyButton } from "@/components/ui/copy-button";
import { Input } from "@/components/ui/input";
import { plural, shortId } from "@/lib/format";
import { pageOffset, projectHref, proposalHref, withSearch } from "@/lib/project-route";
import { PROPOSAL_STATES } from "@/lib/proposal-states";
import { cn } from "@/lib/utils";

import { REPO_LABELS, REPOS, RepoTag } from "./repo-tag";
import { isActiveState } from "./review-data";

const PAGE_SIZE = 25;
const STATE_IDS = ["open", "draft", "merged", "closed"] as const;
const SORTS = ["recent", "oldest"] as const;

type SearchParams = { get(name: string): string | null };

/** The free-text search, minus its `author:`, `bookmark:`, and `status:ready` filter words. */
function parseSearch(raw: string): { text: string; author: string; bookmark: string; ready: boolean } {
  let author = "";
  let bookmark = "";
  let ready = false;
  let inPhrase = false;
  const words = raw.trim().split(/\s+/).filter((word) => {
    if (inPhrase || word.includes('"')) {
      if ((word.match(/"/g)?.length ?? 0) % 2 !== 0) inPhrase = !inPhrase;
      return true;
    }
    const lower = word.toLowerCase();
    if (lower.startsWith("author:") && word.length > "author:".length) {
      author = word.slice("author:".length);
      return false;
    }
    if (lower.startsWith("bookmark:") && word.length > "bookmark:".length) {
      bookmark = word.slice("bookmark:".length);
      return false;
    }
    if (lower === "status:ready" || lower === "is:ready") {
      ready = true;
      return false;
    }
    return true;
  });
  return { text: words.join(" "), author, bookmark, ready };
}

function EmptyPage({ base, filtered }: { base: string; filtered: boolean }) {
  return (
    <EmptyState
      title={filtered ? "No matching proposals" : "No proposals yet"}
      action={filtered && <Button size="sm" variant="secondary" render={<a href={base} />}>Clear filters</Button>}
    >
      {filtered ? "Try a different search or clear your filters."
        : "Push a bookmark with shl push, then propose it here, or run shl pr to open an anonymous proposal."}
    </EmptyState>
  );
}

export async function ProposalIndex({ path, searchParams }: { path: string; searchParams: SearchParams }) {
  const state = STATE_IDS.find((id) => id === searchParams.get("state")) ?? "open";
  const repo = REPOS.find((id) => id === searchParams.get("repo")) ?? null;
  const q = (searchParams.get("q") ?? "").trim();
  const parsed = parseSearch(q);
  const author = parsed.author || searchParams.get("author") || "";
  const selectedSort = searchParams.get("sort");
  const defaultSort = (hasText: boolean) => hasText ? "relevance" : "recent";
  const sort = SORTS.find((id) => id === selectedSort) ?? defaultSort(Boolean(parsed.text));
  const ready = searchParams.get("ready") === "1" || parsed.ready;
  const offset = pageOffset(searchParams);

  const base = projectHref(path, "/proposals");
  const hrefFor = (change: { repo?: string | null; state?: string; author?: string; sort?: string; q?: string; ready?: boolean; offset?: number }) => {
    const next = { repo, state, author, sort, q, ready, offset, ...change };
    const params = new URLSearchParams();
    if (next.repo) params.set("repo", next.repo);
    if (next.state !== "open") params.set("state", next.state);
    if (next.q) params.set("q", next.q);
    if (next.author) params.set("author", next.author);
    if (next.sort !== defaultSort(Boolean(parseSearch(next.q).text))) params.set("sort", next.sort);
    if (next.ready) params.set("ready", "1");
    if (next.offset > 0) params.set("offset", String(next.offset));
    return withSearch(base, params);
  };

  // A visitor reads whole lists: a page for each search and set of filters would have no end.
  const visiting = (await visitorUser()) === null;
  const [index, page, live] = await Promise.all([
    proposalIndex(path, repo),
    projectProposals(path, repo, state, author || null, parsed.bookmark || null, parsed.text || null, sort, ready, offset, PAGE_SIZE),
    visiting ? null : projectLiveStamp.reactive(path),
  ]);
  const rows = page.proposals;
  const filtered = Boolean(repo || parsed.text || parsed.bookmark || author || ready);

  return (
    <section aria-label="Project proposals" className="flex min-w-0 flex-col gap-5">
      {live && <LiveRefresh seed={live} />}
      <WithAccount otherwise={<SearchArea />}>
        <SearchArea list={{
          noun: "proposals",
          base,
          value: q,
          fields: {
            repo: repo ?? "",
            state: state === "open" ? "" : state,
            author: searchParams.get("author") ?? "",
            sort: selectedSort ?? "",
            ready: searchParams.get("ready") === "1" ? "1" : "",
          },
          placeholder: "Filter proposals by text, author:, bookmark:, or status:ready…",
          maxLength: 160,
        }} />
      </WithAccount>

      <div className="flex flex-wrap items-center justify-between gap-3">
        <SectionNav
          label="Proposal state"
          active={state}
          size="lg"
          plainCounts
          scroll
          className="min-w-0 max-w-full max-sm:w-full"
          linkClassName="max-sm:px-1.5"
          items={STATE_IDS.map((id) => ({
            id,
            label: PROPOSAL_STATES[id].label,
            href: hrefFor({ state: id, offset: 0 }),
            count: index.counts[id],
            countLabel: "proposals",
          }))}
        />
        {index.repos.length > 0 && (
          <SectionNav
            label="Repository"
            active={repo ?? "all"}
            size="lg"
            className="max-sm:w-full sm:me-auto"
            listClassName="max-sm:w-full"
            linkClassName="max-sm:grow max-sm:basis-0"
            items={[
              { id: "all", label: "All", href: hrefFor({ repo: null, offset: 0 }) },
              ...index.repos.map((id) => ({ id, label: REPO_LABELS[id], href: hrefFor({ repo: id, offset: 0 }) })),
            ]}
          />
        )}
        <WithAccount>
          <ProposalFilters base={base} repo={repo} state={state}
            q={[parsed.text, parsed.bookmark && `bookmark:${parsed.bookmark}`].filter(Boolean).join(" ")}
            author={author} authors={index.authors} sort={sort} ready={ready} hasText={Boolean(parsed.text)} />
        </WithAccount>
      </div>

      <div className="grid min-w-0 items-start gap-4 lg:grid-cols-[minmax(0,1fr)_300px]">
        <div className="flex min-w-0 flex-col gap-4">
          {rows.length > 0 ? (
            <Card size="sm" className="gap-0 p-0">
              <ul className="divide-y divide-border">
                {rows.map((proposal) => <ProposalRow key={proposal.number} path={path} proposal={proposal} />)}
              </ul>
            </Card>
          ) : (
            <EmptyPage base={base} filtered={filtered} />
          )}
          <PageLinks
            label="Proposal pages"
            previous={offset > 0 ? hrefFor({ offset: Math.max(0, offset - PAGE_SIZE) }) : null}
            next={page.more ? hrefFor({ offset: offset + PAGE_SIZE }) : null}
          />

          {state === "open" && !filtered && index.recently_merged.length > 0 && (
            <div className="flex min-w-0 flex-col gap-2">
              <h2 className="text-caption font-bold tracking-wide text-muted-foreground uppercase">Recently merged</h2>
              <Card size="sm" className="gap-0 p-0">
                <ul className="divide-y divide-border">
                  {index.recently_merged.map((proposal) => (
                    <li key={proposal.number}>
                      <a href={proposalHref(path, proposal.number)} className="flex min-w-0 items-baseline gap-3 px-4 py-2.5 focus-ring hover:bg-secondary/50">
                        <span aria-hidden className="font-bold text-success">✓</span>
                        {/* On a phone the title has the first line for itself. */}
                        <span className="flex min-w-0 flex-1 items-center gap-x-3 gap-y-1.5 max-sm:flex-wrap">
                          <span className="min-w-0 truncate text-label max-sm:w-full">
                            <span className="text-muted-foreground">#{proposal.number}</span> {proposal.title}
                          </span>
                          <RepoTag repo={proposal.repo} />
                          <Badge size="sm" className="border-border font-bold max-sm:max-w-full max-sm:truncate">{proposal.source_ref}</Badge>
                          {proposal.merged_at && (
                            <span className="ms-auto shrink-0 text-caption text-muted-foreground">
                              merged <Time value={proposal.merged_at} />
                            </span>
                          )}
                        </span>
                      </a>
                    </li>
                  ))}
                </ul>
              </Card>
            </div>
          )}
        </div>

        <aside className="flex min-w-0 flex-col gap-2.5">
          <Card size="sm" className="gap-2 p-3.5">
            <h2 className="font-bold">Propose from the CLI</h2>
            <p className="text-caption">Push and open an anonymous proposal straight from jj, no bookmark needed. Run it again to update.</p>
            <div className="flex items-center justify-between gap-2 rounded-sm border bg-background px-2 py-1.5 text-caption">
              <code className="font-mono">$ shl pr</code>
              <CopyButton value="shl pr" size="sm" variant="ghost" className="h-auto px-1 text-caption">Copy</CopyButton>
            </div>
          </Card>
          {/* These bookmarks are the project's own. A subproject's are proposed with the CLI. */}
          {(repo === null || repo === "code") && <Card size="sm" className={cn("gap-2 p-3.5", visiting && "hidden account:flex")}>
            <h2 className="font-bold">Ready to propose</h2>
            {visiting ? (
              // A visitor doesn't get them, so a user sees this until their page loads.
              <OutlineBar className="h-8 w-full rounded-sm" />
            ) : index.bookmarks.length > 0 ? (
              <ul className="flex flex-col gap-3">
                {index.bookmarks.map((bookmark) => (
                  <li key={bookmark.name} className="flex items-center justify-between gap-2">
                    <span className="flex min-w-0 flex-col text-caption">
                      <span className="truncate font-bold">{bookmark.name}</span>
                      <span className="text-muted-foreground">head committed <Time value={bookmark.head_committed_at} /></span>
                    </span>
                    <Button
                      size="sm"
                      variant="secondary"
                      render={<a href={withSearch(projectHref(path, "/proposals/new"), new URLSearchParams({ bookmark: bookmark.name }))} />}
                    >
                      Propose
                    </Button>
                  </li>
                ))}
              </ul>
            ) : (
              <p className="text-caption text-muted-foreground">Push a bookmark and it shows up here.</p>
            )}
          </Card>}
        </aside>
      </div>
    </section>
  );
}

const STATE_PILLS = {
  draft: { tone: "outline", text: "Draft" },
  merged: { tone: "success", text: "Merged" },
  closed: { tone: "neutral", text: "Closed" },
} as const;

function ProposalRow({ path, proposal }: { path: string; proposal: ProposalSummary }) {
  const titleMatch = proposal.snippet?.title;
  const highlightTitle = titleMatch?.some((part) => part.matched)
    && titleMatch.map((part) => part.text).join("") === proposal.title;
  const stacked = proposal.group_count > 1 || proposal.merged_groups > 0;
  const pill = proposal.state !== "open"
    ? STATE_PILLS[proposal.state]
    : stacked
      ? { tone: "neutral" as const, text: `${proposal.merged_groups}/${proposal.group_count} groups merged` }
      : proposal.next_group_mergeable
        ? { tone: "success" as const, text: "Ready to merge" }
        : null;
  const status = proposal.gate_error
    ? "Stack unavailable"
    : proposal.next_group_mergeable
      ? "Ready to merge"
      : proposal.state === "open" ? "Not ready to merge" : PROPOSAL_STATES[proposal.state].label;
  return (
    <li>
      <a
        href={proposalHref(path, proposal.number)}
        data-list-row
        className="flex min-w-0 items-center gap-4 py-3.5 ps-4 pe-5 focus-ring hover:bg-secondary/40"
      >
        <span aria-hidden className="grid size-9 shrink-0 place-items-center rounded-sm border bg-background text-body font-bold">⇢</span>
        <span className="flex min-w-0 flex-1 flex-col gap-1.5">
          <span className="flex min-w-0 items-center gap-2">
            <span className="shrink-0 font-mono text-[13px] text-muted-foreground">#{proposal.number}</span>
            <span className="truncate text-label font-bold">
              {titleMatch && highlightTitle ? <SearchHighlight parts={titleMatch} /> : proposal.title}
            </span>
            {pill && <Badge tone={pill.tone} size="sm" className={cn(pill.tone === "neutral" && "border-border")}>{pill.text}</Badge>}
          </span>
          {proposal.snippet?.body.some((part) => part.matched) && (
            <span className="line-clamp-2 break-words text-caption text-muted-foreground">
              <SearchHighlight parts={proposal.snippet.body} />
            </span>
          )}
          <span className="flex min-w-0 flex-wrap items-center gap-2 text-caption text-muted-foreground">
            <RepoTag repo={proposal.repo} />
            <Badge size="sm" className="max-w-full truncate border-border font-bold">{proposal.source_ref} → {proposal.to_bookmark}</Badge>
            <span className="truncate">
              {proposal.head_change_id && `${shortId(proposal.head_change_id)} · `}{proposal.change_count ?? "?"} {plural(proposal.change_count ?? 0, "change")} · by {proposal.author} · updated <Time value={proposal.updated_at} />
              {proposal.closes.length > 0 && ` · closes ${proposal.closes.map((number) => `#${number}`).join(", ")}`}
            </span>
          </span>
        </span>
        <span className="hidden shrink-0 flex-col items-end gap-1 text-caption sm:flex">
          <span className={cn("flex items-center gap-1", proposal.next_group_mergeable ? "text-success" : "text-muted-foreground")}>
            <span aria-hidden>{proposal.next_group_mergeable ? "✓" : "·"}</span>
            {status}
          </span>
          {isActiveState(proposal.state) && <span className="text-muted-foreground">{proposal.checks_required ? "Checks required" : "Checks not required"}</span>}
        </span>
      </a>
    </li>
  );
}

/** The New bookmark proposal page: the preview of `?bookmark=`, or a chooser when it is missing. */
export async function NewProposal({ path, searchParams }: { path: string; searchParams: SearchParams }) {
  const bookmark = searchParams.get("bookmark")?.trim() ?? "";
  const target = searchParams.get("target") || null;
  const candidates = bookmark ? [] : (await proposalIndex(path, null)).bookmarks;
  const back = projectHref(path, "/proposals");

  return (
    <section aria-label="New proposal" className="flex min-w-0 flex-col gap-5">
      <SearchArea />
      <div className="flex min-w-0 flex-col gap-2.5">
        <BackLink href={back}>← All proposals</BackLink>
        <h1 className="font-display text-tab text-foreground">
          Propose {bookmark || "a bookmark"}
        </h1>
      </div>

      <div className="grid min-w-0 items-start gap-4 lg:grid-cols-[minmax(0,1fr)_300px]">
        <div className="min-w-0">
          {bookmark ? (
            <Preview path={path} bookmark={bookmark} target={target} />
          ) : (
            <Card size="sm" className="gap-3 p-4">
              <h2 className="font-bold">Choose a bookmark to propose</h2>
              <p className="text-caption text-muted-foreground">These pushed bookmarks have no active proposal yet.</p>
              {candidates.length > 0 ? (
                <ul className="flex flex-col gap-2">
                  {candidates.map((candidate) => (
                    <li key={candidate.name} className="flex items-center justify-between gap-3 rounded-sm border p-2.5">
                      <span className="flex min-w-0 flex-col text-caption">
                        <span className="font-bold">{candidate.name}</span>
                        <span className="text-muted-foreground">{candidate.head_change_prefix} · head committed <Time value={candidate.head_committed_at} /></span>
                      </span>
                      <Button size="sm" variant="secondary" render={<a href={withSearch(projectHref(path, "/proposals/new"), new URLSearchParams({ bookmark: candidate.name }))} />}>Propose</Button>
                    </li>
                  ))}
                </ul>
              ) : (
                <p className="text-caption text-muted-foreground">No pushed bookmarks are waiting for a proposal. Push one with <code className="font-mono">shl push &lt;name&gt;</code>.</p>
              )}
              <form action={projectHref(path, "/proposals/new")} method="get" className="flex gap-2">
                <Input name="bookmark" aria-label="Bookmark name" placeholder="Bookmark name" required />
                <Button type="submit" variant="secondary">Preview</Button>
              </form>
            </Card>
          )}
        </div>

        <aside className="flex min-w-0 flex-col gap-2.5">
          <Card size="sm" className="gap-2 p-3.5">
            <h2 className="font-bold">Push from the CLI</h2>
            <div className="rounded-sm border bg-background px-3.5 py-3 text-caption">
              <code className="font-mono">$ shl push {bookmark || "<bookmark>"}</code>
            </div>
            <p className="text-caption text-muted-foreground">Or skip bookmarks and run <code className="font-mono">shl pr</code> to open an anonymous proposal directly from jj.</p>
          </Card>
          <Card size="sm" className="gap-2 p-3.5">
            <h2 className="font-bold">After you create it</h2>
            <ul className="flex list-disc flex-col gap-1 ps-4 text-caption">
              <li>Each merge group merges separately.</li>
              <li>Pushing {bookmark || "the bookmark"} again adds a revision.</li>
            </ul>
          </Card>
        </aside>
      </div>
    </section>
  );
}

async function Preview({ path, bookmark, target }: { path: string; bookmark: string; target: string | null }) {
  const refs = await projectRefs(path);
  const selected = target ?? refs.defaultBookmark;
  const targets = refs.bookmarks.filter((ref) => !ref.conflicted && ref.name !== bookmark).map((ref) => ref.name);
  const preview = await settle(proposalPreview(path, bookmark, selected));
  const failed = "failed" in preview;
  return (
    <NewProposalForm
      key={JSON.stringify([path, bookmark])}
      path={path}
      bookmark={bookmark}
      target={selected}
      targets={targets}
      preview={failed ? null : preview}
      previewError={failed ? preview.failed : null}
    />
  );
}
