"use client";

import * as React from "react";
import { refresh } from "@treatjs/client";
import { FormErrors, useField, useFieldArray, useForm } from "@treatjs/react";
import type { ProposalMergeStrategy, ProposalReviewState, ProposalState } from "$/enums";
import type { ProposalDetail, ProposalGroup } from "$/proposals/dto";
import type { MergeOptions, MergeResult } from "$/proposals/merge";
import type { ProposalReviewProgress } from "$/proposals/reviews";
import {
  addProposalCut,
  commentOnProposal,
  editProposal,
  mergeProposal,
  moveProposalCut,
  previewMerge,
  removeProposalCut,
  setProposalGroupDraft,
  setProposalState,
  submitProposalReview,
} from "$/proposals/rpc";
import { FieldIssues } from "@/components/field-issues";
import { LiningFigures } from "@/components/lining-figures";
import { errorMessage } from "@/components/problem";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogClose, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { MarkdownEditor } from "@/components/ui/markdown-editor";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { RadioGroup, RadioGroupItem } from "@/components/ui/radio-group";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Snippet } from "@/components/ui/snippet";
import { Textarea } from "@/components/ui/textarea";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";
import { firstLine, plural, shortId } from "@/lib/format";
import { commitRev } from "@/lib/project-route";

import { ClosesField } from "./closes-field";
import { groupNumber, unmergedGroups } from "./review-data";
import { useAction } from "./use-action";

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
  const action = useAction();
  if (!detail.can_edit || item.state === "merged") return null;
  const setState = (state: ProposalState) => action.run(() => setProposalState(path, item.number, state));
  return (
    <div className="flex items-center gap-2">
      <ActionError error={action.error} />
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
          {editing && <ProposalEditForm path={path} detail={detail} onDone={() => setEditing(false)} />}
        </DialogContent>
      </Dialog>
    </div>
  );
}

function ProposalEditForm({ path, detail, onDone }: { path: string; detail: ProposalDetail; onDone: () => void }) {
  const closes = detail.issues.map((issue) => issue.number);
  const form = useForm(editProposal, {
    initial: { path, number: detail.proposal.number, title: detail.proposal.title, body: detail.body, closes },
  });
  const pathField = useField(form.fields.path);
  const number = useField(form.fields.number);
  const title = useField(form.fields.title);
  const body = useField(form.fields.body);
  const closeList = useFieldArray(form.fields.closes);
  return (
    <form {...form.props} className="grid gap-3" onSubmit={(event) => {
      event.preventDefault();
      void form.submit().then((outcome) => {
        if (outcome.type !== "success") return;
        onDone();
        void refresh().catch(() => window.location.reload());
      });
    }}>
      {form.hidden}
      <input {...pathField.input({ type: "hidden" })} />
      <input {...number.input({ type: "hidden" })} />
      <input {...body.input({ type: "hidden" })} />
      <label className="grid gap-1" htmlFor={title.id}>Title<Input {...title.input({ required: true, maxLength: 200 })} /></label>
      <FieldIssues field={title} />
      <MarkdownEditor aria-label="Description" variant="comment" value={body.value} onChange={body.set} />
      <FieldIssues field={body} />
      <ClosesField list={closeList} initial={closes} />
      <FormErrors form={form} />
      <DialogFooter>
        <DialogClose render={<Button type="button" variant="secondary" />}>Cancel</DialogClose>
        <Button type="submit" disabled={form.pending || !title.value.trim()}>Save changes</Button>
      </DialogFooter>
    </form>
  );
}

export function ProposalComposer({ path, detail, progress, pendingCount }: {
  path: string; detail: ProposalDetail; progress: ProposalReviewProgress; pendingCount: number;
}) {
  const [body, setBody] = React.useState("");
  const action = useAction();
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
  ["commented", "Comment"],
  ["approved", "Approve"],
  ["changes_requested", "Request changes"],
] as const;

/** How many changes of a group the review popover lists before it sums up the rest. */
const LISTED_CHANGES = 3;

/**
 * The review popover. The page decides what it reviews: `group` (an unmerged merge group), or
 * every unmerged change when it is absent. The trigger names that scope; inside, a segmented
 * verdict, a summary, and a submit button named after the verdict. `size` sizes the trigger to
 * the controls beside it (`sm` by default).
 */
export function ProposalReview({ path, detail, progress, group, pendingCount = 0, initialBody = "", size = "sm" }: {
  path: string; detail: ProposalDetail; progress: ProposalReviewProgress; group?: ProposalGroup; pendingCount?: number; initialBody?: string;
  size?: "sm" | "xl";
}) {
  const item = detail.proposal;
  const unmerged = unmergedGroups(detail);
  // A proposal of one unmerged group reviews that group either way, so it needs no scope name.
  const grouped = unmerged.length > 1;
  const scoped = grouped ? group : undefined;
  const [open, setOpen] = React.useState(false);
  const [verdict, setVerdict] = React.useState<ProposalReviewState>("commented");
  const [summary, setSummary] = React.useState("");
  const action = useAction();
  if ((item.state !== "open" && item.state !== "draft") || !item.head_commit_id || !detail.commits.length) return null;
  const needsBody = verdict === "commented" && pendingCount === 0;
  const reviewed = new Set(progress.reviewed_changes);
  const changeIds = scoped ? scoped.change_ids : unmerged.flatMap((entry) => entry.change_ids);
  const reviewedCount = changeIds.filter((changeId) => reviewed.has(changeId)).length;
  const changes = `${changeIds.length} ${plural(changeIds.length, "change")}`;
  const scopeName = scoped ? `Group ${groupNumber(detail, scoped)}` : grouped ? "all" : "";
  const help = verdict === "approved"
    ? scoped ? `Approves the ${changes} of ${scopeName} at their current commits.` : `Approves ${changeIds.length === 1 ? "the change" : `all ${changes}`} at their current commits.`
    : verdict === "changes_requested" ? "Explain what should change before merging." : "Feedback without a verdict.";
  return (
    <Popover open={open} onOpenChange={(next) => {
      if (next && !open) setSummary(initialBody);
      if (!action.pending) setOpen(next);
    }}>
      <PopoverTrigger render={<Button size={size} />}><LiningFigures>{scopeName ? `Review ${scopeName}` : "Review"}</LiningFigures> ▾</PopoverTrigger>
      <PopoverContent align="end" className="w-90 max-w-[calc(100vw-2rem)]">
        <form className="grid gap-3" onSubmit={(event) => {
          event.preventDefault();
          void action.run(() => submitProposalReview(path, item.number, verdict, summary.trim() || null, scoped?.id ?? null, item.head_commit_id), () => setOpen(false));
        }}>
          <div className="grid gap-0.5">
            <h2 className="font-semibold">
              <LiningFigures>{scoped ? `Review ${scopeName}${scoped.title ? ` · ${scoped.title}` : ""}` : grouped ? "Review all unmerged changes" : "Review"}</LiningFigures>
            </h2>
            <p className="text-caption text-muted-foreground">
              {changes}{!scoped && grouped && ` in ${unmerged.length} groups`} · {reviewedCount} of {changeIds.length} reviewed{item.revision ? ` · revision ${item.revision}` : ""}
            </p>
          </div>
          {scoped && (
            <ul className="grid gap-0.5 text-caption">
              {scoped.change_ids.slice(0, LISTED_CHANGES).map((changeId) => {
                const commit = detail.commits.find((entry) => entry.change_id === changeId);
                return (
                  <li key={changeId} className="flex min-w-0 gap-1.5">
                    <code className="shrink-0 text-muted-foreground">{shortId(changeId)}</code>
                    <span className="truncate">{commit ? firstLine(commit) : "(no description set)"}</span>
                  </li>
                );
              })}
              {scoped.change_ids.length > LISTED_CHANGES && (
                <li className="text-muted-foreground">and {scoped.change_ids.length - LISTED_CHANGES} more</li>
              )}
            </ul>
          )}
          {detail.viewer_is_author ? (
            <p className="text-caption text-muted-foreground">As the author, you can comment. Reviewers approve or request changes.</p>
          ) : (
            <div className="grid gap-1.5">
              <ToggleGroup type="single" aria-label="Verdict" value={verdict} className="w-full"
                // Pressing the picked verdict again asks for none; the controlled value keeps it.
                onValueChange={(next) => next && setVerdict(next as ProposalReviewState)}>
                {verdicts.map(([value, label]) => <ToggleGroupItem key={value} value={value} className="flex-1">{label}</ToggleGroupItem>)}
              </ToggleGroup>
              <p className="text-caption text-muted-foreground"><LiningFigures>{help}</LiningFigures></p>
            </div>
          )}
          <Textarea aria-label="Review summary" placeholder={detail.viewer_is_author ? "A note for reviewers…" : `${needsBody ? "Summary" : "Optional summary"} for ${item.author}…`} value={summary} onChange={(event) => setSummary(event.target.value)} />
          <ActionError error={action.error} />
          <div className="flex items-center justify-end gap-2">
            {pendingCount > 0 && <p className="mr-auto text-caption text-muted-foreground">{pendingCount} pending {plural(pendingCount, "comment")} will be posted</p>}
            <Button type="submit" size="sm" disabled={action.pending || (needsBody && !summary.trim())}>{verdicts.find(([value]) => value === verdict)?.[1]}</Button>
          </div>
        </form>
      </PopoverContent>
    </Popover>
  );
}

export function GroupReadiness({ path, number, id, draft }: {
  path: string; number: number; id: string; draft: boolean;
}) {
  const action = useAction();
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
  const action = useAction();
  const [destination, setDestination] = React.useState("");
  if (!existing) return (
    <div className="flex items-center justify-center gap-2 border-t py-0.5 text-caption text-muted-foreground">
      <Button variant="ghost" size="sm" className="h-6" disabled={action.pending} onClick={() => action.run(() => addProposalCut(path, number, change))}>✂ Split here</Button>
      <ActionError error={action.error} />
    </div>
  );
  return (
    <div className="flex flex-wrap items-center justify-between gap-x-2 gap-y-1 border-y border-primary/40 bg-secondary px-4 py-1 text-caption">
      <span>✂ Cut point after <code>{shortId(change)}</code></span>
      <div className="flex items-center gap-1">
        {alternatives.length > 0 && <Popover>
          <PopoverTrigger render={<Button variant="ghost" size="sm" className="h-6" disabled={action.pending} />}>Move</PopoverTrigger>
          <PopoverContent align="end" className="w-56">
            <label className="grid gap-1">After change<select className="rounded border bg-background p-1 font-mono" value={destination} onChange={(event) => setDestination(event.target.value)}>
              <option value="">Choose a cut point</option>
              {alternatives.map((id) => <option key={id} value={id}>{shortId(id)}</option>)}
            </select></label>
            <Button size="sm" disabled={action.pending || !destination} onClick={() => action.run(() => moveProposalCut(path, number, change, destination))}>Move cut point</Button>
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
  const grouped = detail.groups.length > 1;
  const consecutive = unmerged.findIndex((group) => !group.gates?.mergeable);
  const max = consecutive === -1 ? unmerged.length : consecutive;
  const [open, setOpen] = React.useState(false);
  const [count, setCount] = React.useState(1);
  const [strategy, setStrategy] = React.useState<ProposalMergeStrategy>("rebase");
  const [deleteBookmark, setDeleteBookmark] = React.useState(false);
  const [closeIssues, setCloseIssues] = React.useState(true);
  const [plan, setPlan] = React.useState<{ key: string; result: MergeResult } | { key: string; error: string } | null>(null);
  const action = useAction();
  const head = item.head_commit_id;
  const final = count === unmerged.length;
  const deleteSource = final && item.source_kind === "bookmark" && deleteBookmark;
  const closeLinked = final && closeIssues;
  const key = `${head}:${count}:${strategy}:${deleteSource}:${closeLinked}`;
  const current = plan?.key === key ? plan : null;
  React.useEffect(() => {
    if (!open || !head) return;
    let cancelled = false;
    const options: MergeOptions = { head_commit_id: head, groups: count, strategy, delete_bookmark: deleteSource, close_issues: closeLinked };
    void previewMerge(path, item.number, options).then(
      (result) => { if (!cancelled) setPlan({ key, result }); },
      (error) => { if (!cancelled) setPlan({ key, error: errorMessage(error) }); },
    );
    return () => { cancelled = true; };
  }, [open, path, item.number, head, count, strategy, deleteSource, closeLinked, key]);
  if (!head || !group) return null;
  const options: MergeOptions = { head_commit_id: head, groups: count, strategy, delete_bookmark: deleteSource, close_issues: closeLinked };
  const next = groupNumber(detail, group);
  const range = (count: number) => count > 1 ? `Groups ${next}–${next + count - 1}` : `Group ${next}`;
  const label = grouped ? `Merge ${range(count)}` : "Merge proposal";
  const changes = unmerged.slice(0, count).reduce((sum, group) => sum + group.change_ids.length, 0);
  return (
    <div className="grid gap-2">
      {/* Groups merge in stack order, so the ready ones are the run at the front of the stack. */}
      <Button size="sm" disabled={!max} onClick={() => {
        setPlan(null);
        setStrategy("rebase");
        setCount(Math.max(1, max));
        setOpen(true);
      }}>
        <LiningFigures>{grouped ? `Merge ${range(Math.max(1, max))}…` : "Merge proposal…"}</LiningFigures>
      </Button>
      {max > 1 && <p className="text-caption text-muted-foreground"><LiningFigures>{`${max} groups are ready to merge in order.`}</LiningFigures></p>}
      <Dialog open={open} onOpenChange={(next) => { if (!action.pending) setOpen(next); }}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle><LiningFigures>{label}</LiningFigures> into {item.to_bookmark}</DialogTitle>
            <DialogDescription>#{item.number} · {item.title} · {changes} {plural(changes, "change")}</DialogDescription>
          </DialogHeader>
          {max > 1 && (
            <div className="flex items-center gap-2 text-label">
              <span id="merge-groups-label">Merge</span>
              <Select<string> value={String(count)} disabled={action.pending}
                items={Object.fromEntries(Array.from({ length: max }, (_, index) => [String(index + 1), range(index + 1)]))}
                onValueChange={(value) => {
                  if (value === null) return;
                  setCount(Number(value));
                  // Only one group squashes into one change.
                  if (Number(value) > 1) setStrategy("rebase");
                }}>
                <SelectTrigger aria-labelledby="merge-groups-label" fit="widest">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {Array.from({ length: max }, (_, index) => (
                    <SelectItem key={index} value={String(index + 1)}><LiningFigures>{range(index + 1)}</LiningFigures></SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
          )}
          <RadioGroup aria-label="Merge strategy" value={strategy} onValueChange={(value) => setStrategy(value as ProposalMergeStrategy)} disabled={action.pending} className="gap-2.5">
            {([["rebase", `Keep ${changes === 1 ? "the change" : `all ${changes} changes`} (rebase)`, "Preserves the original change IDs."], ["squash", "Squash into one change", "Combines a merge group into one change on the target."]] as const).filter(([mode]) => count === 1 || mode === "rebase").map(([mode, title, description]) => (
              <label key={mode} className="flex cursor-pointer items-start gap-2.5">
                <RadioGroupItem value={mode} className="mt-0.5" />
                <span className="grid"><span className="font-bold">{title}</span><span className="text-caption text-muted-foreground">{description}</span></span>
              </label>
            ))}
          </RadioGroup>
          <div aria-live="polite" className="grid gap-1 rounded-md border bg-secondary p-3 font-mono text-caption">
            {current === null ? <p>Preparing merge preview…</p> : "error" in current
              ? <ActionError error={current.error} /> : <>
                <p>{item.to_bookmark} · {shortId(current.result.old_target)} → {shortId(current.result.new_target)}</p>
                {current.result.remaining.length > 0 && <p>{current.result.remaining.length} remaining {plural(current.result.remaining.length, "change")} rebased onto the new {item.to_bookmark}{current.result.remaining.some((change) => change.conflicted) && " · conflicts to resolve"}</p>}
              </>}
          </div>
          {final && item.source_kind === "bookmark" && <label className="flex items-center gap-2"><Checkbox checked={deleteBookmark} onCheckedChange={setDeleteBookmark} />Delete {item.source_ref} after merging</label>}
          {item.source_kind === "anonymous" && <p className="text-caption text-muted-foreground">{item.source_ref} auto-deletes when the final group merges.</p>}
          {detail.issues.length > 0 && (final ? <label className="flex items-center gap-2"><Checkbox checked={closeIssues} onCheckedChange={setCloseIssues} />Close linked issues</label> : <p className="text-caption text-muted-foreground">Linked issues stay open until the final group lands.</p>)}
          <ActionError error={action.error} />
          <DialogFooter>
            <DialogClose render={<Button variant="secondary" disabled={action.pending} />}>Cancel</DialogClose>
            <Button disabled={action.pending || !current || !("result" in current)} onClick={() => action.run(() => mergeProposal(path, item.number, options), () => setOpen(false))}>{label}</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}
