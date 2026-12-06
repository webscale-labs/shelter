"use client";

import * as React from "react";
import XIcon from "@hugeicons/core-free-icons/Cancel01Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { createProposal } from "$/proposals/rpc";
import type { ProposalPreview } from "$/proposals/web_index";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { projectHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

/**
 * The creation form of a bookmark proposal. The stack, title and body come from the server's
 * preview (the same stack engine the create path validates); cut points only choose merge-group
 * boundaries, which the server revalidates from the change IDs it is sent.
 */
export function NewProposalForm({ path, preview }: { path: string; preview: ProposalPreview }) {
  const [title, setTitle] = React.useState(preview.title);
  const [body, setBody] = React.useState(preview.body);
  const [cuts, setCuts] = React.useState<ReadonlySet<number>>(new Set());
  const [draft, setDraft] = React.useState(false);
  const [closes, setCloses] = React.useState<number[]>([]);
  const [issue, setIssue] = React.useState("");
  const [issueError, setIssueError] = React.useState<string | null>(null);
  const [error, setError] = React.useState<string | null>(null);
  const [pending, setPending] = React.useState(false);
  const lock = React.useRef(false);

  const groupStarts = React.useMemo(() => {
    const starts = new Set<number>([0]);
    for (const index of cuts) starts.add(index + 1);
    return starts;
  }, [cuts]);

  function toggleCut(index: number) {
    setCuts((current) => {
      const next = new Set(current);
      if (next.has(index)) next.delete(index);
      else next.add(index);
      return next;
    });
  }

  function addIssue() {
    const value = issue.trim().replace(/^#/, "");
    const number = Number(value);
    if (!/^[1-9]\d*$/.test(value) || number > 2147483647) {
      setIssueError("Enter an issue number, like 139.");
      return;
    }
    setIssueError(null);
    setCloses((current) => current.includes(number) ? current : [...current, number]);
    setIssue("");
  }

  async function submit(event: React.FormEvent) {
    event.preventDefault();
    const trimmed = title.trim();
    if (!trimmed) {
      setError("A proposal needs a title.");
      return;
    }
    if (lock.current) return;
    lock.current = true;
    setPending(true);
    setError(null);
    const cutIds = [...cuts].sort((a, b) => a - b).map((index) => preview.commits[index].change_id);
    try {
      const created = await createProposal(
        path,
        preview.bookmark,
        trimmed,
        body.trim() || null,
        preview.to_bookmark,
        draft,
        cutIds,
        closes,
      );
      window.location.assign(projectHref(path, "/proposals/[number]", { number: created.proposal.number }));
    } catch (error) {
      setError(error instanceof Error ? error.message : String(error));
      lock.current = false;
      setPending(false);
    }
  }

  const base = preview.base_change_prefix;
  return (
    <form onSubmit={submit} className="flex min-w-0 flex-col">
      <Card size="sm" className="gap-4 p-[18px]">
        <div className="flex flex-wrap items-center gap-2.5 text-caption">
          <span className="font-bold">From</span>
          <Badge size="sm" className="border-border font-mono font-bold">
            {preview.bookmark} → {preview.to_bookmark}
          </Badge>
          <span className="text-muted-foreground">
            based on {preview.to_bookmark} {base} · oldest first · {preview.conflicted ? "✕ conflicts" : "✓ no conflicts"}
            {preview.signed ? " · signed" : ""}
          </span>
        </div>

        <div className="flex flex-col overflow-hidden rounded-md border bg-muted">
          {preview.commits.map((commit, index) => (
            <React.Fragment key={commit.commit_id}>
              <div className={cn("flex items-center gap-2.5 border-b px-3 py-2 text-caption last:border-b-0", cuts.has(index - 1) && "border-b-border")}>
                <span aria-hidden className="font-mono">{groupStarts.has(index) ? "◇" : "·"}</span>
                <span className="font-mono">{commit.change_prefix}</span>
                <span className="min-w-0 truncate">{commit.description || "(no description)"}</span>
                {commit.conflicted && <Badge tone="warning" size="sm">conflicted</Badge>}
                {commit.additions !== null && commit.deletions !== null && <span className="ms-auto shrink-0 font-mono text-muted-foreground">
                  <span className="text-success">+{commit.additions}</span> <span className="text-destructive">−{commit.deletions}</span>
                </span>}
              </div>
              {commit.cut_after && (
                <button
                  type="button"
                  onClick={() => toggleCut(index)}
                  aria-pressed={cuts.has(index)}
                  className={cn(
                    "flex items-center gap-2 border-b px-3 py-1 text-[11px] text-muted-foreground focus-ring",
                    cuts.has(index) ? "bg-secondary text-foreground" : "hover:bg-secondary/60",
                  )}
                >
                  <span aria-hidden className="h-px flex-1 bg-border" />
                  <span>{cuts.has(index) ? "✂ Merge group cut here · remove" : "✂ Add merge group cut point here (optional)"}</span>
                  <span aria-hidden className="h-px flex-1 bg-border" />
                </button>
              )}
            </React.Fragment>
          ))}
        </div>
        <p className="-mt-2 text-caption text-muted-foreground">
          {cuts.size === 0 ? "Merged as one group." : `Merged as ${cuts.size + 1} groups, oldest first.`}
        </p>

        <div className="flex flex-col gap-1.5">
          <div className="flex items-center gap-1.5">
            <Label htmlFor="proposal-title">Title</Label>
            <span className="ms-auto text-caption text-muted-foreground">from the first change</span>
          </div>
          <Input id="proposal-title" value={title} onChange={(event) => setTitle(event.target.value)} maxLength={200} required />
        </div>

        <div className="flex flex-col gap-1.5">
          <div className="flex items-center gap-1.5">
            <Label htmlFor="proposal-body">Description</Label>
            <span className="ms-auto text-caption text-muted-foreground">drafted from change descriptions</span>
          </div>
          <Textarea id="proposal-body" value={body} onChange={(event) => setBody(event.target.value)} rows={4} maxLength={20_000} />
        </div>

        <div className="flex flex-col gap-1.5">
          <Label htmlFor="proposal-issue">Closes</Label>
          <div className="flex flex-wrap items-center gap-1.5">
            {closes.map((number) => (
              <Badge key={number} size="sm" className="gap-1">
                #{number}
                <button type="button" aria-label={`Remove issue ${number}`} onClick={() => setCloses((current) => current.filter((value) => value !== number))} className="text-muted-foreground hover:text-foreground">
                  <HugeiconsIcon icon={XIcon} strokeWidth={2} className="size-3" />
                </button>
              </Badge>
            ))}
            <span className="flex items-center gap-1.5">
              <Input
                id="proposal-issue"
                value={issue}
                onChange={(event) => { setIssue(event.target.value); setIssueError(null); }}
                onKeyDown={(event) => { if (event.key === "Enter") { event.preventDefault(); addIssue(); } }}
                placeholder="#139"
                inputMode="numeric"
                aria-label="Issue number to close"
                aria-invalid={issueError ? true : undefined}
                className="h-7 w-24"
              />
              <Button type="button" size="sm" variant="ghost" className="text-caption font-bold" onClick={() => addIssue()}>+ Add issue</Button>
            </span>
          </div>
          {issueError && <p role="alert" className="text-caption text-destructive">{issueError}</p>}
          <p className="text-caption text-muted-foreground">The issues close when the proposal's final group merges.</p>
        </div>

        <div className="flex flex-wrap items-center gap-2 pt-1">
          <label className="mr-auto flex items-center gap-2 text-caption"><input type="checkbox" checked={draft} onChange={(event) => setDraft(event.target.checked)} />Create as draft</label>
          {error && <p role="alert" className="min-w-0 flex-1 text-caption text-destructive">{error}</p>}
          <Button type="button" variant="secondary" render={<a href={projectHref(path, "/proposals")} />}>Cancel</Button>
          <Button type="submit" status={pending ? "loading" : error ? "error" : undefined} disabled={pending}>
            Create proposal
          </Button>
        </div>
      </Card>
    </form>
  );
}
