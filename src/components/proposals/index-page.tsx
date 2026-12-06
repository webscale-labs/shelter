import Search01Icon from "@hugeicons/core-free-icons/Search01Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { projectProposals } from "$/proposals/rpc";
import { proposalIndex, proposalPreview } from "$/proposals/web_index";
import type { ProposalSummary } from "$/proposals/dto";
import { NewProposalForm } from "@/components/proposals/new-proposal-form";
import { ProposalFilters } from "@/components/proposals/proposal-filters";
import { SearchHighlight } from "@/components/search-highlight";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { CopyButton } from "@/components/ui/copy-button";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { Input } from "@/components/ui/input";
import { projectHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

const PAGE_SIZE = 25;
const stateLabels = { open: "Open", draft: "Draft", merged: "Merged", closed: "Closed" };

type SearchParams = { get(name: string): string | null };

const relative = new Intl.RelativeTimeFormat("en", { numeric: "auto" });
const units = [[604800, "week"], [86400, "day"], [3600, "hour"], [60, "minute"]] as const;

/** A compact age: "2 hours ago", "3 days ago". */
function age(value: string | null | undefined): string {
  if (!value) return "unknown";
  const seconds = Math.round((Date.parse(value) - Date.now()) / 1000);
  const unit = units.find(([length]) => Math.abs(seconds) >= length);
  if (!unit) return "just now";
  return relative.format(Math.round(seconds / unit[0]), unit[1]);
}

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

/** The page-level proposal search: a real GET form that also understands `author:` and `status:ready`. */
export function ProposalSearch({ path, searchParams }: { path: string; searchParams: SearchParams }) {
  const base = projectHref(path, "/proposals");
  const state = searchParams.get("state");
  const author = searchParams.get("author");
  const sort = searchParams.get("sort");
  const ready = searchParams.get("ready");
  return (
    <form action={base} method="get" role="search" className="flex items-center gap-3 rounded-lg border bg-background px-4 py-2.5">
      <HugeiconsIcon aria-hidden icon={Search01Icon} strokeWidth={2} className="size-5 shrink-0 text-muted-foreground" />
      {state && state !== "open" && <input type="hidden" name="state" value={state} />}
      {author && <input type="hidden" name="author" value={author} />}
      {sort && <input type="hidden" name="sort" value={sort} />}
      {ready === "1" && <input type="hidden" name="ready" value="1" />}
      <Input
        key={searchParams.get("q") ?? ""}
        type="search"
        name="q"
        aria-label="Search proposals"
        maxLength={160}
        defaultValue={searchParams.get("q") ?? ""}
        placeholder="Search proposals and filter by author:, bookmark:, or status:ready…"
        className="min-w-0 flex-1 border-transparent bg-transparent px-1"
      />
      <Button type="submit" variant="secondary" size="sm">Search</Button>
    </form>
  );
}

/** An empty proposal page: no proposals at all, or none match the filters. */
function EmptyPage({ base, filtered }: { base: string; filtered: boolean }) {
  return (
    <Empty className="border border-dashed border-border bg-card">
      <EmptyHeader>
        <EmptyTitle>{filtered ? "No matching proposals" : "No proposals yet"}</EmptyTitle>
        <EmptyDescription>
          {filtered ? "Try a different search or clear your filters."
            : "Push a bookmark with shl push, then propose it here, or run shl pr to open an anonymous proposal."}
        </EmptyDescription>
      </EmptyHeader>
      {filtered && <Button size="sm" variant="secondary" render={<a href={base} />}>Clear filters</Button>}
    </Empty>
  );
}

/** The Proposals section: state tabs, real counts, filters, the page of proposals, and the sidebar. */
export async function ProposalIndex({ path, searchParams }: { path: string; searchParams: SearchParams }) {
  const rawState = searchParams.get("state");
  const state = rawState === "draft" || rawState === "merged" || rawState === "closed" ? rawState : "open";
  const q = (searchParams.get("q") ?? "").trim();
  const parsed = parseSearch(q);
  const author = parsed.author || searchParams.get("author") || "";
  const selectedSort = searchParams.get("sort");
  const defaultSort = (hasText: boolean) => hasText ? "relevance" : "recent";
  const sort = selectedSort === "oldest" || selectedSort === "recent" ? selectedSort : defaultSort(Boolean(parsed.text));
  const ready = searchParams.get("ready") === "1" || parsed.ready;
  const offset = Math.min(2147483647, Math.max(0, Number.parseInt(searchParams.get("offset") ?? "0", 10) || 0));

  const base = projectHref(path, "/proposals");
  const hrefFor = (change: { state?: string; author?: string; sort?: string; q?: string; ready?: boolean; offset?: number }) => {
    const next = { state, author, sort, q, ready, offset, ...change };
    const params = new URLSearchParams();
    if (next.state !== "open") params.set("state", next.state);
    if (next.q) params.set("q", next.q);
    if (next.author) params.set("author", next.author);
    if (next.sort !== defaultSort(Boolean(parseSearch(next.q).text))) params.set("sort", next.sort);
    if (next.ready) params.set("ready", "1");
    if (next.offset > 0) params.set("offset", String(next.offset));
    return params.size ? `${base}?${params}` : base;
  };

  const [index, page] = await Promise.all([
    proposalIndex(path),
    projectProposals(path, state, author || null, parsed.bookmark || null, parsed.text || null, sort, ready, offset, PAGE_SIZE),
  ]);
  const rows = page.proposals;
  const filtered = Boolean(parsed.text || parsed.bookmark || author || ready);

  return (
    <section aria-label="Project proposals" className="flex min-w-0 flex-col gap-5">
      <ProposalSearch path={path} searchParams={searchParams} />

      <div className="flex flex-wrap items-center justify-between gap-3">
        <nav aria-label="Proposal state" className="inline-flex w-fit gap-0.5 rounded-md bg-secondary p-0.5">
          {([
            ["open", "Open", index.counts.open],
            ["draft", "Draft", index.counts.draft],
            ["merged", "Merged", index.counts.merged],
            ["closed", "Closed", index.counts.closed],
          ] as const).map(([value, label, count]) => {
            const active = value === state;
            return (
              <Button
                key={value}
                size="sm"
                variant="ghost"
                className={cn("h-7 gap-1.5", active && "border border-border bg-background text-foreground")}
                render={<a aria-current={active ? "page" : undefined} href={hrefFor({ state: value, offset: 0 })} />}
              >
                {label} <span className="font-mono text-caption text-muted-foreground">{count}</span>
              </Button>
            );
          })}
        </nav>
        <ProposalFilters key={hrefFor({ offset: 0 })} base={base} state={state}
          q={[parsed.text, parsed.bookmark && `bookmark:${parsed.bookmark}`].filter(Boolean).join(" ")}
          author={author} authors={index.authors} sort={sort} ready={ready} hasText={Boolean(parsed.text)} />
      </div>

      <div className="grid min-w-0 items-start gap-4 lg:grid-cols-[minmax(0,1fr)_300px]">
        <div className="flex min-w-0 flex-col gap-4">
          {rows.length > 0 ? (
            <Card size="sm" className="gap-0 p-0">
              <ul className="divide-y divide-border">
                {rows.map((proposal) => <ProposalRow key={proposal.number} path={path} proposal={proposal} checksRequired={index.checks_required} />)}
              </ul>
            </Card>
          ) : (
            <EmptyPage base={base} filtered={filtered} />
          )}
          {(offset > 0 || page.more) && (
            <nav aria-label="Proposal pages" className="flex gap-2">
              {offset > 0 && <Button size="sm" variant="secondary" render={<a href={hrefFor({ offset: Math.max(0, offset - PAGE_SIZE) })} />}>Previous</Button>}
              {page.more && <Button size="sm" variant="secondary" render={<a href={hrefFor({ offset: offset + PAGE_SIZE })} />}>Next</Button>}
            </nav>
          )}

          {state === "open" && !filtered && index.recently_merged.length > 0 && (
            <div className="flex min-w-0 flex-col gap-2">
              <h2 className="text-caption font-bold tracking-wide text-muted-foreground uppercase">Recently merged</h2>
              <Card size="sm" className="gap-0 p-0">
                <ul className="divide-y divide-border">
                  {index.recently_merged.map((proposal) => (
                    <li key={proposal.number}>
                      <a href={projectHref(path, "/proposals/[number]", { number: proposal.number })} className="flex min-w-0 items-center gap-3 px-4 py-2.5 focus-ring hover:bg-secondary/50">
                        <span aria-hidden className="font-bold text-success">✓</span>
                        <span className="min-w-0 truncate text-label">
                          <span className="text-muted-foreground">#{proposal.number}</span> {proposal.title}
                        </span>
                        <Badge size="sm" className="border-border font-bold">{proposal.source_ref}</Badge>
                        <span className="ms-auto shrink-0 text-caption text-muted-foreground">
                          merged {age(proposal.merged_at)}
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
            <p className="text-caption">Push and open an anonymous proposal directly from jj—no bookmark needed. Run again to update it.</p>
            <div className="flex items-center justify-between gap-2 rounded-sm border bg-background px-2 py-1.5 text-caption">
              <code className="font-mono">$ shl pr</code>
              <CopyButton value="shl pr" size="sm" variant="ghost" className="h-auto px-1 text-caption">Copy</CopyButton>
            </div>
          </Card>
          <Card size="sm" className="gap-2 p-3.5">
            <h2 className="font-bold">Pushed bookmarks</h2>
            <p className="text-caption text-muted-foreground">Pushed bookmarks without a proposal yet.</p>
            {index.bookmarks.length > 0 ? (
              <ul className="flex flex-col gap-3">
                {index.bookmarks.map((bookmark) => (
                  <li key={bookmark.name} className="flex items-center justify-between gap-2">
                    <span className="flex min-w-0 flex-col text-caption">
                      <span className="truncate font-bold">{bookmark.name}</span>
                      <span className="text-muted-foreground">head committed {age(bookmark.head_committed_at)}</span>
                    </span>
                    <Button
                      size="sm"
                      variant="secondary"
                      render={<a href={`${projectHref(path, "/proposals/new")}?bookmark=${encodeURIComponent(bookmark.name)}`} />}
                    >
                      Propose
                    </Button>
                  </li>
                ))}
              </ul>
            ) : (
              <p className="text-caption text-muted-foreground">No pushed bookmarks are waiting for a proposal.</p>
            )}
          </Card>
        </aside>
      </div>
    </section>
  );
}

/** One proposal row: number, title, state pill, bookmark, metadata, and the real merge status. */
function ProposalRow({ path, proposal, checksRequired }: { path: string; proposal: ProposalSummary; checksRequired: boolean }) {
  const titleMatch = proposal.snippet?.title;
  const highlightTitle = titleMatch?.some((part) => part.matched)
    && titleMatch.map((part) => part.text).join("") === proposal.title;
  const stacked = proposal.group_count > 1 || proposal.merged_groups > 0;
  const pill = proposal.state === "merged"
    ? { tone: "success" as const, text: "Merged" }
    : proposal.state === "closed"
      ? { tone: "neutral" as const, text: "Closed" }
      : proposal.state === "draft"
        ? { tone: "outline" as const, text: "Draft" }
        : stacked
          ? { tone: "neutral" as const, text: `${proposal.merged_groups}/${proposal.group_count} groups merged` }
          : proposal.next_group_mergeable
            ? { tone: "success" as const, text: "Ready to merge" }
            : null;
  const status = proposal.gate_error
    ? "Stack unavailable"
    : proposal.next_group_mergeable
      ? "Ready to merge"
      : proposal.state === "open" ? "Not ready to merge" : stateLabels[proposal.state];
  return (
    <li>
      <a
        href={projectHref(path, "/proposals/[number]", { number: proposal.number })}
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
            <Badge size="sm" className="max-w-full truncate border-border font-bold">{proposal.source_ref} → {proposal.to_bookmark}</Badge>
            <span className="truncate">
              {proposal.head_change_id && `${proposal.head_change_id.slice(0, 8)} · `}{proposal.change_count ?? "?"} changes · {proposal.source_kind === "anonymous" && "via shl pr "}by {proposal.author} · updated {age(proposal.updated_at)}
              {proposal.closes.length > 0 && ` · closes ${proposal.closes.map((number) => `#${number}`).join(", ")}`}
            </span>
          </span>
        </span>
        <span className="hidden shrink-0 flex-col items-end gap-1 text-caption sm:flex">
          <span className={cn("flex items-center gap-1", proposal.next_group_mergeable ? "text-success" : "text-muted-foreground")}>
            <span aria-hidden>{proposal.next_group_mergeable ? "✓" : "·"}</span>
            {status}
          </span>
          {(proposal.state === "open" || proposal.state === "draft") && <span className="text-muted-foreground">{checksRequired ? "Checks not configured" : "Checks not required"}</span>}
        </span>
      </a>
    </li>
  );
}

/** The New bookmark proposal page: the preview of `?bookmark=`, or a chooser when it is missing. */
export async function NewProposal({ path, searchParams }: { path: string; searchParams: SearchParams }) {
  const bookmark = searchParams.get("bookmark")?.trim() ?? "";
  const candidates = bookmark ? [] : (await proposalIndex(path)).bookmarks;
  const back = projectHref(path, "/proposals");

  return (
    <section aria-label="New proposal" className="flex min-w-0 flex-col gap-5">
      <ProposalSearch path={path} searchParams={searchParams} />
      <div className="flex min-w-0 flex-col gap-2.5">
        <a href={back} className="text-caption font-bold text-muted-foreground focus-ring hover:text-foreground">← All proposals</a>
        <h1 className="font-display text-tab text-foreground">
          Propose {bookmark || "a bookmark"}
        </h1>
        <p className="text-label">Submit a pushed bookmark to be merged into the default bookmark.</p>
      </div>

      <div className="grid min-w-0 items-start gap-4 lg:grid-cols-[minmax(0,1fr)_300px]">
        <div className="min-w-0">
          {bookmark ? (
            <Preview path={path} bookmark={bookmark} />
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
                        <span className="text-muted-foreground">{candidate.head_change_prefix} · head committed {age(candidate.head_committed_at)}</span>
                      </span>
                      <Button size="sm" variant="secondary" render={<a href={`${projectHref(path, "/proposals/new")}?bookmark=${encodeURIComponent(candidate.name)}`} />}>Propose</Button>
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

/** The server-rendered preview, handed to the client form. */
async function Preview({ path, bookmark }: { path: string; bookmark: string }) {
  let preview;
  try {
    preview = await proposalPreview(path, bookmark, null);
  } catch (error) {
    return (
      <Card size="sm" className="gap-2 border-destructive/40 p-4">
        <h2 className="font-bold">This bookmark can't be proposed</h2>
        <p className="text-caption text-destructive">{error instanceof Error ? error.message : String(error)}</p>
        <Button size="sm" variant="secondary" render={<a href={projectHref(path, "/proposals/new")} />}>Choose another bookmark</Button>
      </Card>
    );
  }
  return <NewProposalForm path={path} preview={preview} />;
}
