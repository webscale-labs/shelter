"use client";

import * as React from "react";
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
  reopenProposal,
  setProposalGroupDraft,
  setProposalState,
  submitProposalReview,
} from "$/proposals/rpc";
import { FieldIssues } from "@/components/field-issues";
import { HiddenFields } from "@/components/hidden-fields";
import { LiningFigures } from "@/components/lining-figures";
import { errorMessage } from "@/components/problem";
import { SingleToggleGroup } from "@/components/ui/single-toggle-group";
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
import { shellWord } from "@/lib/commands";
import { firstLine, plural, shortId } from "@/lib/format";
import { commitRev, subprojectSlug } from "@/lib/project-route";

import { ClosesField } from "./closes-field";
import { groupCommits, groupNumber, isActiveState, unmergedGroups } from "./review-data";
import { useAction } from "./use-action";

function ActionError({ error }: { error: string | null }) {
  return error && <p role="alert" className="text-caption text-destructive">{error}</p>;
}

export function ProposalCheckout({ path, detail }: { path: string; detail: ProposalDetail }) {
  const { proposal: item } = detail;
  if (!item.head_commit_id) return null;
  const anonymous = isActiveState(item.state) && item.source_kind === "anonymous";
  const command = anonymous ? `shl pr checkout ${item.number}` : `jj new ${shellWord(commitRev(item.head_commit_id))}`;
  return (
    <Popover>
      <PopoverTrigger render={<Button variant="secondary" size="sm" />}>Check out ▾</PopoverTrigger>
      <PopoverContent align="end" className="w-96 max-w-[90vw]">
        <p className="font-semibold">Check out proposal #{item.number}</p>
        {subprojectSlug(path) && <p className="text-caption text-muted-foreground">Run this in a clone of <code>{path}</code>.</p>}
        {!anonymous && <Snippet prompt copyButton="text">shl fetch</Snippet>}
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
            ? <DropdownMenuItem onClick={() => action.run(() => reopenProposal(path, item.number))}>Reopen proposal</DropdownMenuItem>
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
    initial: {
      path, number: detail.proposal.number, title: detail.proposal.title, body: detail.body, closes,
      openedTitle: detail.proposal.title, openedBody: detail.body, openedCloses: closes,
    },
  });
  const pathField = useField(form.fields.path);
  const number = useField(form.fields.number);
  const title = useField(form.fields.title);
  const body = useField(form.fields.body);
  const closeList = useFieldArray(form.fields.closes);
  const openedCloses = useFieldArray(form.fields.openedCloses);
  return (
    <form {...form.props} className="grid gap-3" onSubmit={(event) => {
      event.preventDefault();
      void form.submit().then((outcome) => { if (outcome.type === "success") onDone(); });
    }}>
      {form.hidden}
      <input {...pathField.input({ type: "hidden" })} />
      <input {...number.input({ type: "hidden" })} />
      <input {...body.input({ type: "hidden" })} />
      <HiddenFields fields={[form.fields.openedTitle, form.fields.openedBody, ...openedCloses.items.map((item) => item.fields)]} />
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
  const form = useForm(commentOnProposal, { initial: { path, number: detail.proposal.number, body: "" } });
  const pathField = useField(form.fields.path);
  const number = useField(form.fields.number);
  const body = useField(form.fields.body);
  const id = React.useId();
  // The review popover holds a form of its own, so the comment form ends before the buttons.
  return (
    <div className="grid gap-2">
      <form {...form.props} id={id} className="grid gap-2">
        {form.hidden}
        <input {...pathField.input({ type: "hidden" })} />
        <input {...number.input({ type: "hidden" })} />
        <input {...body.input({ type: "hidden" })} />
        <MarkdownEditor variant="comment" aria-label="Proposal comment" value={body.value} onChange={body.set}
          placeholder="Leave a comment or start a review…" disabled={form.pending} />
        <FieldIssues field={body} />
        <FormErrors form={form} />
      </form>
      <div className="flex flex-wrap justify-end gap-2">
        <Button type="submit" form={id} size="sm" variant="secondary" disabled={!body.value.trim() || form.pending}>Comment</Button>
        {isActiveState(detail.proposal.state)
          ? <ProposalReview path={path} detail={detail} progress={progress} pendingCount={pendingCount} initialBody={body.value} />
          : pendingCount > 0 && <PostHeldComments path={path} number={detail.proposal.number} count={pendingCount} />}
      </div>
    </div>
  );
}

/** Posts what the user held for a review that can't be submitted any more. */
function PostHeldComments({ path, number, count }: { path: string; number: number; count: number }) {
  const form = useForm(submitProposalReview, {
    initial: { path, number, reviewState: "commented", body: "", groupId: "", commitIds: [], headCommitId: "" },
  });
  const { fields } = form;
  return (
    <form {...form.props}>
      {form.hidden}
      <HiddenFields fields={[fields.path, fields.number, fields.reviewState, fields.body, fields.groupId, fields.headCommitId]} />
      <Button type="submit" size="sm" disabled={form.pending}>Post {count} pending {plural(count, "comment")}</Button>
      <FormErrors form={form} />
    </form>
  );
}

const VERDICTS: readonly (readonly [ProposalReviewState, string])[] = [
  ["commented", "Comment"],
  ["approved", "Approve"],
  ["changes_requested", "Request changes"],
];

const LISTED_CHANGES = 3;

/**
 * The page decides what the review covers: `group` (an unmerged merge group), or every unmerged
 * change when it is absent.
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
  const commitIds = scoped ? groupCommits(detail, scoped).map((commit) => commit.commit_id) : [];
  const form = useForm(submitProposalReview, {
    // A cut can give the group other commits, which the server then refuses as not reviewed.
    key: `${scoped?.id ?? ""}#${item.head_commit_id ?? ""}#${commitIds[0] ?? ""}#${commitIds.length}`,
    initial: {
      path,
      number: item.number,
      reviewState: "commented",
      body: "",
      groupId: scoped?.id ?? "",
      commitIds,
      headCommitId: item.head_commit_id ?? "",
    },
  });
  const pathField = useField(form.fields.path);
  const number = useField(form.fields.number);
  const verdict = useField(form.fields.reviewState);
  const body = useField(form.fields.body);
  const groupId = useField(form.fields.groupId);
  const commitList = useFieldArray(form.fields.commitIds);
  const head = useField(form.fields.headCommitId);
  if (!isActiveState(item.state) || !item.head_commit_id || !detail.commits.length) return null;
  const needsBody = verdict.value === "commented" && pendingCount === 0;
  const reviewed = new Set(progress.reviewed_changes);
  const changeIds = scoped ? scoped.change_ids : unmerged.flatMap((entry) => entry.change_ids);
  const reviewedCount = changeIds.filter((changeId) => reviewed.has(changeId)).length;
  const changes = `${changeIds.length} ${plural(changeIds.length, "change")}`;
  const scopeName = scoped ? `Group ${groupNumber(detail, scoped)}` : grouped ? "all" : "";
  const help = verdict.value === "approved"
    ? scoped ? `Approves the ${changes} of ${scopeName} at their current commits.` : `Approves ${changeIds.length === 1 ? "the change" : `all ${changes}`} at their current commits.`
    : verdict.value === "changes_requested" ? "Explain what should change before merging." : "Feedback without a verdict.";
  return (
    <Popover open={open} onOpenChange={(next) => {
      if (next && !open) body.set(initialBody);
      if (!form.pending) setOpen(next);
    }}>
      <PopoverTrigger render={<Button size={size} />}><LiningFigures>{scopeName ? `Review ${scopeName}` : "Review"}</LiningFigures> ▾</PopoverTrigger>
      <PopoverContent align="end" className="w-90 max-w-[calc(100vw-2rem)]">
        <form {...form.props} className="grid gap-3" onSubmit={(event) => {
          event.preventDefault();
          void form.submit().then((outcome) => { if (outcome.type === "success") setOpen(false); });
        }}>
          {form.hidden}
          <input {...pathField.input({ type: "hidden" })} />
          <input {...number.input({ type: "hidden" })} />
          <input {...verdict.input({ type: "hidden" })} />
          <input {...groupId.input({ type: "hidden" })} />
          <HiddenFields fields={commitList.items.map((item) => item.fields)} />
          <input {...head.input({ type: "hidden" })} />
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
              <SingleToggleGroup label="Verdict" options={VERDICTS} value={verdict.value} onValueChange={verdict.set}
                className="w-full" itemClassName="flex-1" />
              <p className="text-caption text-muted-foreground"><LiningFigures>{help}</LiningFigures></p>
            </div>
          )}
          <Textarea {...body.textarea()} aria-label="Review summary" placeholder={detail.viewer_is_author ? "A note for reviewers…" : `${needsBody ? "Summary" : "Optional summary"} for ${item.author}…`} />
          <FieldIssues field={body} />
          <FormErrors form={form} />
          <div className="flex items-center justify-end gap-2">
            {pendingCount > 0 && <p className="mr-auto text-caption text-muted-foreground">{pendingCount} pending {plural(pendingCount, "comment")} will be posted</p>}
            <Button type="submit" size="sm" disabled={form.pending || (needsBody && !body.value.trim())}>{VERDICTS.find(([value]) => value === verdict.value)?.[1]}</Button>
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
          </PopoverContent>
        </Popover>}
        <Button variant="ghost" size="sm" className="h-6" disabled={action.pending} onClick={() => action.run(() => removeProposalCut(path, number, change))}>Remove</Button>
      </div>
      <ActionError error={action.error} />
    </div>
  );
}

const MERGE_STRATEGIES: readonly { value: ProposalMergeStrategy; title: (changes: number) => string; description: string }[] = [
  {
    value: "rebase",
    title: (changes) => `Keep ${changes === 1 ? "the change" : `all ${changes} changes`} (rebase)`,
    description: "Preserves the original change IDs.",
  },
  { value: "squash", title: () => "Squash into one change", description: "Combines a merge group into one change on the target." },
];

export function MergeProposalControls({ path, detail }: { path: string; detail: ProposalDetail }) {
  const item = detail.proposal;
  const unmerged = unmergedGroups(detail);
  const group = unmerged[0];
  const grouped = detail.groups.length > 1;
  const consecutive = unmerged.findIndex((group) => !group.gates?.mergeable);
  const max = consecutive === -1 ? unmerged.length : consecutive;
  const counts = Array.from({ length: max }, (_, index) => index + 1);
  const initialCount = Math.max(1, max);
  const [open, setOpen] = React.useState(false);
  const [count, setCount] = React.useState(1);
  const [strategy, setStrategy] = React.useState<ProposalMergeStrategy>("rebase");
  const [deleteBookmark, setDeleteBookmark] = React.useState(false);
  const [closeIssues, setCloseIssues] = React.useState(true);
  const [plan, setPlan] = React.useState<{ key: string; result: MergeResult } | { key: string; error: string } | null>(null);
  const action = useAction();
  const groupsLabel = React.useId();
  const head = item.head_commit_id;
  const final = count === unmerged.length;
  const deleteSource = final && item.source_kind === "bookmark" && deleteBookmark;
  const key = `${head}:${count}:${strategy}:${deleteSource}:${closeIssues}`;
  // A partial merge finishes the proposal too if the target already has the rest, as any preview of
  // these groups says. The server closes issues only then.
  const finishes = final || (plan !== null && "result" in plan && plan.key.startsWith(`${head}:${count}:`) && plan.result.remaining.length === 0);
  const current = plan?.key === key ? plan : null;
  const options = React.useMemo<MergeOptions | null>(
    () => head ? { head_commit_id: head, groups: count, strategy, delete_bookmark: deleteSource, close_issues: closeIssues } : null,
    [head, count, strategy, deleteSource, closeIssues],
  );
  React.useEffect(() => {
    if (!open || !options) return;
    let cancelled = false;
    void previewMerge(path, item.number, options).then(
      (result) => { if (!cancelled) setPlan({ key, result }); },
      (error) => { if (!cancelled) setPlan({ key, error: errorMessage(error) }); },
    );
    return () => { cancelled = true; };
  }, [open, path, item.number, options, key]);
  if (!options || !group) return null;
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
        setCount(initialCount);
        setOpen(true);
      }}>
        <LiningFigures>{grouped ? `Merge ${range(initialCount)}…` : "Merge proposal…"}</LiningFigures>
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
              <span id={groupsLabel}>Merge</span>
              <Select<string> value={String(count)} disabled={action.pending}
                items={Object.fromEntries(counts.map((option) => [String(option), range(option)]))}
                onValueChange={(value) => {
                  if (value === null) return;
                  setCount(Number(value));
                  // Only one group squashes into one change.
                  if (Number(value) > 1) setStrategy("rebase");
                }}>
                <SelectTrigger aria-labelledby={groupsLabel} fit="widest">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {counts.map((option) => (
                    <SelectItem key={option} value={String(option)}><LiningFigures>{range(option)}</LiningFigures></SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
          )}
          <RadioGroup aria-label="Merge strategy" value={strategy} disabled={action.pending} className="gap-2.5"
            onValueChange={(value) => {
              const picked = MERGE_STRATEGIES.find((option) => option.value === value);
              if (picked) setStrategy(picked.value);
            }}>
            {MERGE_STRATEGIES.filter((option) => count === 1 || option.value === "rebase").map((option) => (
              <label key={option.value} className="flex cursor-pointer items-start gap-2.5">
                <RadioGroupItem value={option.value} className="mt-0.5" />
                <span className="grid"><span className="font-bold">{option.title(changes)}</span><span className="text-caption text-muted-foreground">{option.description}</span></span>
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
          {detail.issues.length > 0 && (finishes ? <label className="flex items-center gap-2"><Checkbox checked={closeIssues} onCheckedChange={setCloseIssues} />Close linked issues</label> : <p className="text-caption text-muted-foreground">Linked issues stay open until the final group lands.</p>)}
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
