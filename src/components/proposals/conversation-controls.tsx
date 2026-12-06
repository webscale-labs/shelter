"use client";

import * as React from "react";
import { refresh } from "@treatjs/vite/client";
import type { ProposalMergeStrategy, ProposalReviewState, ProposalState } from "$/enums";
import type { ProposalDetail } from "$/proposals/dto";
import type { MergeResult } from "$/proposals/merge";
import type { ProposalReviewProgress } from "$/proposals/reviews";
import {
  commentOnProposal,
  mergeProposal,
  removeProposalCut,
  setProposalCut,
  setProposalGroupDraft,
  submitProposalReview,
  updateProposal,
} from "$/proposals/rpc";
import { Button } from "@/components/ui/button";
import { Dialog, DialogClose, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { MarkdownEditor } from "@/components/ui/markdown-editor";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { Snippet } from "@/components/ui/snippet";
import { Textarea } from "@/components/ui/textarea";
import { commitRev } from "@/lib/project-route";

const errorMessage = (error: unknown) => error instanceof Error ? error.message : String(error);

function useMutation() {
  const [pending, setPending] = React.useState(false);
  const [error, setError] = React.useState<string | null>(null);
  const lock = React.useRef(false);
  async function run(action: () => Promise<unknown>, onSuccess?: () => void) {
    if (lock.current) return;
    lock.current = true;
    setPending(true);
    setError(null);
    try {
      await action();
      onSuccess?.();
      await refresh().catch(() => window.location.reload());
    } catch (error) {
      setError(errorMessage(error));
    } finally {
      lock.current = false;
      setPending(false);
    }
  }
  return { pending, error, run };
}

function ActionError({ error }: { error: string | null }) {
  return error && <p role="alert" className="text-caption text-destructive">{error}</p>;
}

export function ProposalCheckout({ detail }: { detail: ProposalDetail }) {
  const { proposal: item } = detail;
  if (!item.head_commit_id) return null;
  const active = item.state === "draft" || item.state === "open";
  const command = active && item.source_kind === "anonymous"
    ? `shl pr checkout ${item.number}`
    : `jj new '${commitRev(item.head_commit_id)}'`;
  return (
    <Popover>
      <PopoverTrigger render={<Button variant="secondary" size="sm" />}>Check out ▾</PopoverTrigger>
      <PopoverContent align="end" className="w-96 max-w-[90vw]">
        <p className="font-semibold">Check out proposal #{item.number}</p>
        {!(active && item.source_kind === "anonymous") && <Snippet prompt copyButton="text">shl fetch</Snippet>}
        <Snippet prompt copyButton="text">{command}</Snippet>
      </PopoverContent>
    </Popover>
  );
}

export function ProposalMenu({ path, detail }: { path: string; detail: ProposalDetail }) {
  const item = detail.proposal;
  const [editing, setEditing] = React.useState(false);
  const [title, setTitle] = React.useState(item.title);
  const [body, setBody] = React.useState(detail.body);
  const action = useMutation();
  if (!detail.can_edit || item.state === "merged") return null;
  const setState = (state: ProposalState) => action.run(() => updateProposal(path, item.number, null, null, state));
  return (
    <div className="flex items-center gap-2">
      <ActionError error={editing ? null : action.error} />
      <DropdownMenu>
        <DropdownMenuTrigger render={<Button variant="secondary" size="icon-sm" aria-label="Proposal actions" disabled={action.pending} />}>···</DropdownMenuTrigger>
        <DropdownMenuContent align="end">
          <DropdownMenuItem onClick={() => setEditing(true)}>Edit title and description</DropdownMenuItem>
          {item.state === "draft" && <DropdownMenuItem onClick={() => setState("open")}>Mark ready for review</DropdownMenuItem>}
          {item.state === "open" && <DropdownMenuItem onClick={() => setState("draft")}>Convert to draft</DropdownMenuItem>}
          {item.state === "closed"
            ? <DropdownMenuItem onClick={() => setState("open")}>Reopen proposal</DropdownMenuItem>
            : <DropdownMenuItem onClick={() => setState("closed")}>Close proposal</DropdownMenuItem>}
        </DropdownMenuContent>
      </DropdownMenu>
      <Dialog open={editing} onOpenChange={setEditing}>
        <DialogContent>
          <DialogHeader><DialogTitle>Edit proposal #{item.number}</DialogTitle></DialogHeader>
          <form className="grid gap-3" onSubmit={(event) => {
            event.preventDefault();
            void action.run(() => updateProposal(path, item.number, title, body, null), () => setEditing(false));
          }}>
            <label className="grid gap-1">Title<Input value={title} required onChange={(event) => setTitle(event.target.value)} /></label>
            <MarkdownEditor aria-label="Description" variant="comment" value={body} onChange={setBody} />
            <ActionError error={action.error} />
            <DialogFooter>
              <DialogClose render={<Button type="button" variant="secondary" />}>Cancel</DialogClose>
              <Button type="submit" disabled={action.pending || !title.trim()}>Save changes</Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  );
}

export function ProposalComposer({ path, detail, progress, pendingCount }: {
  path: string; detail: ProposalDetail; progress: ProposalReviewProgress; pendingCount: number;
}) {
  const [body, setBody] = React.useState("");
  const action = useMutation();
  const comment = () => {
    if (body.trim()) void action.run(() => commentOnProposal(path, detail.proposal.number, body), () => setBody(""));
  };
  return (
    <div className="grid gap-2">
      <MarkdownEditor variant="comment" aria-label="Proposal comment" value={body} onChange={setBody}
        placeholder="Leave a comment or start a review…" disabled={action.pending} />
      <ActionError error={action.error} />
      <div className="flex flex-wrap justify-end gap-2">
        <Button size="sm" variant="secondary" onClick={comment} disabled={!body.trim() || action.pending}>Comment</Button>
        <ProposalReview path={path} detail={detail} progress={progress} pendingCount={pendingCount} initialBody={body} />
      </div>
    </div>
  );
}

const verdicts = [
  ["commented", "Comment", "Feedback without a verdict"],
  ["approved", "Approve", "Approve the commits in this review"],
  ["changes_requested", "Request changes", "Explain what should change before merging"],
] as const;

export function ProposalReview({ path, detail, progress, groupId, pendingCount = 0, initialBody = "" }: {
  path: string; detail: ProposalDetail; progress: ProposalReviewProgress; groupId?: string; pendingCount?: number; initialBody?: string;
}) {
  const item = detail.proposal;
  const unmerged = detail.groups.filter((group) => group.state !== "merged" && group.id && group.change_ids.length > 0);
  const scoped = unmerged.find((group) => group.id === groupId) ?? unmerged[0];
  const grouped = detail.groups.length > 1 && scoped !== undefined;
  const groupNumber = scoped ? detail.groups.indexOf(scoped) + 1 : 0;
  const [open, setOpen] = React.useState(false);
  const [scope, setScope] = React.useState("");
  const [verdict, setVerdict] = React.useState<ProposalReviewState>("commented");
  const [summary, setSummary] = React.useState("");
  const action = useMutation();
  if ((item.state !== "open" && item.state !== "draft") || !item.head_commit_id || !detail.commits.length) return null;
  const needsBody = verdict === "commented" && pendingCount === 0;
  return (
    <Popover open={open} onOpenChange={(next) => {
      if (next && !open) {
        setScope(grouped ? scoped.id : "");
        setSummary(initialBody);
      }
      if (!action.pending) setOpen(next);
    }}>
      <PopoverTrigger render={<Button size="sm" />}>{grouped ? `Review Group ${groupNumber}` : "Review"} ▾</PopoverTrigger>
      <PopoverContent align="end" className="w-90 max-w-[calc(100vw-2rem)]">
        <form className="grid gap-3" onSubmit={(event) => {
          event.preventDefault();
          void action.run(() => submitProposalReview(path, item.number, verdict, summary.trim() || null, scope || null, item.head_commit_id), () => setOpen(false));
        }}>
          <h2 className="font-semibold">Finish your review</h2>
          <p className="text-caption text-muted-foreground">{item.revision ? `Revision ${item.revision} · ` : ""}{progress.changes_reviewed} of {progress.change_count} changes reviewed</p>
          {grouped && <fieldset className="grid gap-1 rounded-md border p-2.5">
            <legend className="px-1 text-caption text-muted-foreground">Scope</legend>
            <label className="flex items-center gap-2"><input type="radio" checked={scope === scoped.id} onChange={() => setScope(scoped.id)} />Group {groupNumber} · {scoped.title ?? `${scoped.change_ids.length} changes`}</label>
            <label className="flex items-center gap-2"><input type="radio" checked={!scope} onChange={() => setScope("")} />All unmerged changes</label>
          </fieldset>}
          <fieldset className="grid gap-2" aria-label="Verdict">
            {verdicts.map(([value, label, help]) => (
              <label key={value} className="flex cursor-pointer items-start gap-2.5 rounded-md border p-2.5 has-checked:border-primary has-checked:bg-secondary">
                <input className="mt-1" type="radio" name="verdict" checked={verdict === value} onChange={() => setVerdict(value)} />
                <span className="grid"><strong>{label}</strong><span className="text-caption text-muted-foreground">{help}</span></span>
              </label>
            ))}
          </fieldset>
          <Textarea aria-label="Review summary" placeholder={`Optional summary for ${item.author}…`} value={summary} onChange={(event) => setSummary(event.target.value)} />
          <ActionError error={action.error} />
          <div className="flex items-center justify-end gap-2">
            {pendingCount > 0 && <p className="mr-auto text-caption text-muted-foreground">{pendingCount} pending {pendingCount === 1 ? "comment" : "comments"}{scope && " across the stack"}</p>}
            <Button type="submit" size="sm" disabled={action.pending || (needsBody && !summary.trim())}>Submit review</Button>
          </div>
        </form>
      </PopoverContent>
    </Popover>
  );
}

export function GroupReadiness({ path, number, id, draft }: {
  path: string; number: number; id: string; draft: boolean;
}) {
  const action = useMutation();
  return <>
    <Button variant="ghost" size="sm" className="h-6" disabled={action.pending}
      onClick={() => action.run(() => setProposalGroupDraft(path, number, id, !draft))}>
      {draft ? "Mark ready" : "Mark draft"}
    </Button>
    <ActionError error={action.error} />
  </>;
}

export function CutPoint({ path, number, change, existing, alternatives }: {
  path: string; number: number; change: string; existing?: boolean; alternatives: string[];
}) {
  const action = useMutation();
  const [destination, setDestination] = React.useState("");
  if (!existing) return (
    <div className="flex items-center justify-center gap-2 border-t py-0.5 text-caption text-muted-foreground">
      <Button variant="ghost" size="sm" className="h-6" disabled={action.pending} onClick={() => action.run(() => setProposalCut(path, number, change, null))}>✂ Split here</Button>
      <ActionError error={action.error} />
    </div>
  );
  return (
    <div className="flex flex-wrap items-center justify-between gap-x-2 gap-y-1 border-y border-primary/40 bg-secondary px-4 py-1 text-caption">
      <span>✂ Cut point after <code>{change.slice(0, 8)}</code></span>
      <div className="flex items-center gap-1">
        {alternatives.length > 0 && <Popover>
          <PopoverTrigger render={<Button variant="ghost" size="sm" className="h-6" disabled={action.pending} />}>Move</PopoverTrigger>
          <PopoverContent align="end" className="w-56">
            <label className="grid gap-1">After change<select className="rounded border bg-background p-1 font-mono" value={destination} onChange={(event) => setDestination(event.target.value)}>
              <option value="">Choose a cut point</option>
              {alternatives.map((id) => <option key={id} value={id}>{id.slice(0, 8)}</option>)}
            </select></label>
            <Button size="sm" disabled={action.pending || !destination} onClick={() => action.run(() => setProposalCut(path, number, destination, change))}>Move cut point</Button>
            <ActionError error={action.error} />
          </PopoverContent>
        </Popover>}
        <Button variant="ghost" size="sm" className="h-6" disabled={action.pending} onClick={() => action.run(() => removeProposalCut(path, number, change))}>Remove</Button>
      </div>
      <ActionError error={action.error} />
    </div>
  );
}

export function MergeProposalControls({ path, detail }: { path: string; detail: ProposalDetail }) {
  const item = detail.proposal;
  const unmerged = detail.groups.filter((group) => group.state !== "merged");
  const group = unmerged[0];
  const next = detail.groups.length - unmerged.length + 1;
  const grouped = detail.groups.length > 1;
  const consecutive = unmerged.findIndex((group) => !group.gates?.mergeable);
  const max = consecutive === -1 ? unmerged.length : consecutive;
  const [open, setOpen] = React.useState(false);
  const [count, setCount] = React.useState(1);
  const [strategy, setStrategy] = React.useState<ProposalMergeStrategy>("rebase");
  const [deleteBookmark, setDeleteBookmark] = React.useState(false);
  const [closeIssues, setCloseIssues] = React.useState(true);
  const [plan, setPlan] = React.useState<{ key: string; result: MergeResult } | { key: string; error: string } | null>(null);
  const action = useMutation();
  const head = item.head_commit_id;
  const final = count === unmerged.length;
  const deleteSource = final && item.source_kind === "bookmark" && deleteBookmark;
  const closeLinked = final && closeIssues;
  const key = `${head}:${count}:${strategy}:${deleteSource}:${closeLinked}`;
  const current = plan?.key === key ? plan : null;
  React.useEffect(() => {
    if (!open || !head) return;
    let cancelled = false;
    void mergeProposal(path, item.number, head, count, strategy, null, deleteSource, closeLinked, true).then(
      (result) => { if (!cancelled) setPlan({ key, result }); },
      (error) => { if (!cancelled) setPlan({ key, error: errorMessage(error) }); },
    );
    return () => { cancelled = true; };
  }, [open, path, item.number, head, count, strategy, deleteSource, closeLinked, key]);
  if (!head || !group) return null;
  const label = count > 1 ? `Merge Groups ${next}–${next + count - 1}` : grouped ? `Merge Group ${next}` : "Merge proposal";
  const changes = unmerged.slice(0, count).reduce((sum, group) => sum + group.change_ids.length, 0);
  function launch(strategy: ProposalMergeStrategy, count = 1) {
    setPlan(null);
    setStrategy(strategy);
    setCount(count);
    setOpen(true);
  }
  return (
    <div className="grid gap-2">
      <Button size="sm" disabled={!max} onClick={() => launch("rebase")}>{grouped ? `Merge Group ${next} (${group.change_ids.length} ${group.change_ids.length === 1 ? "change" : "changes"})` : "Merge all changes individually"}</Button>
      <Button variant="secondary" size="sm" disabled={!max} onClick={() => launch("squash")}>{grouped ? `Squash Group ${next} into 1 change` : "Squash into one change"}</Button>
      {max > 1 && <Button variant="secondary" size="sm" onClick={() => launch("rebase", max)}>Merge Groups {next}–{next + max - 1}</Button>}
      <Dialog open={open} onOpenChange={(next) => { if (!action.pending) setOpen(next); }}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>{label} into {item.to_bookmark}</DialogTitle>
            <DialogDescription>#{item.number} · {item.title} · {changes} {changes === 1 ? "change" : "changes"}</DialogDescription>
          </DialogHeader>
          <fieldset className="grid gap-2" aria-label="Merge strategy" disabled={action.pending}>
            {([["rebase", `Keep ${changes === 1 ? "the change" : `all ${changes} changes`} (rebase)`, "Preserves the original change IDs."], ["squash", "Squash into one change", "Combines a merge group into one change on the target."]] as const).filter(([mode]) => count === 1 || mode === "rebase").map(([mode, title, description]) => (
              <label key={mode} className="flex cursor-pointer items-start gap-2.5 rounded-md border p-3 has-checked:border-primary has-checked:bg-secondary">
                <input className="mt-1" type="radio" name="strategy" checked={strategy === mode} onChange={() => setStrategy(mode)} />
                <span className="grid"><strong>{title}</strong><span className="text-caption text-muted-foreground">{description}</span></span>
              </label>
            ))}
          </fieldset>
          <div aria-live="polite" className="grid gap-1 rounded-md border bg-secondary p-3 font-mono text-caption">
            {current === null ? <p>Preparing merge preview…</p> : "error" in current
              ? <ActionError error={current.error} /> : <>
                <p>{item.to_bookmark} · {current.result.old_target.slice(0, 8)} → {current.result.new_target.slice(0, 8)}</p>
                {current.result.remaining.length > 0 && <p>{current.result.remaining.length} remaining changes rebased onto the new {item.to_bookmark}{current.result.remaining.some((change) => change.conflicted) && " · conflicts to resolve"}</p>}
              </>}
          </div>
          {final && item.source_kind === "bookmark" && <label className="flex items-center gap-2"><input type="checkbox" checked={deleteBookmark} onChange={(event) => setDeleteBookmark(event.target.checked)} />Delete {item.source_ref} after merging</label>}
          {item.source_kind === "anonymous" && <p className="text-caption text-muted-foreground">{item.source_ref} auto-deletes when the final group merges.</p>}
          {detail.issues.length > 0 && (final ? <label className="flex items-center gap-2"><input type="checkbox" checked={closeIssues} onChange={(event) => setCloseIssues(event.target.checked)} />Close linked issues</label> : <p className="text-caption text-muted-foreground">Linked issues stay open until the final group lands.</p>)}
          <ActionError error={action.error} />
          <DialogFooter>
            <DialogClose render={<Button variant="secondary" disabled={action.pending} />}>Cancel</DialogClose>
            <Button disabled={action.pending || !current || !("result" in current)} onClick={() => action.run(() => mergeProposal(path, item.number, head, count, strategy, null, deleteSource, closeLinked, false), () => setOpen(false))}>{label}</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}
