"use client";

import * as React from "react";
import { navigate } from "@treatjs/client";
import { FormErrors, type ListItem, useField, useFieldArray, useForm } from "@treatjs/react";
import { createProposal } from "$/proposals/rpc";
import type { ProposalPreview } from "$/proposals/web_index";
import { FieldIssues } from "@/components/field-issues";
import { errorMessage } from "@/components/problem";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { projectHref, withSearch } from "@/lib/project-route";
import { cn } from "@/lib/utils";

import { ClosesField } from "./closes-field";

const EMPTY_CUTS: readonly string[] = [];

/**
 * The creation form of a bookmark proposal. The stack, title and body come from the server's
 * preview (the same stack engine the create path validates); cut points only choose merge-group
 * boundaries, which the server revalidates from the change IDs it is sent.
 */
export function NewProposalForm({ path, bookmark, target, targets, preview, previewError }: {
  path: string;
  bookmark: string;
  target: string;
  targets: string[];
  preview: ProposalPreview | null;
  previewError: string | null;
}) {
  const form = useForm(createProposal, {
    initial: {
      path,
      bookmark,
      toBookmark: preview?.to_bookmark ?? target,
      title: preview?.title ?? "",
      body: preview?.body ?? "",
      draft: false,
      cuts: [],
      closes: [],
    },
  });
  const pathField = useField(form.fields.path);
  const bookmarkField = useField(form.fields.bookmark);
  const toBookmark = useField(form.fields.toBookmark);
  const title = useField(form.fields.title);
  const body = useField(form.fields.body);
  const draft = useField(form.fields.draft);
  const cutList = useFieldArray(form.fields.cuts);
  const closeList = useFieldArray(form.fields.closes);
  // The cut list submits the change IDs; this mirrors them in order, so an ID's position names its
  // list item.
  const [cutSelection, setCutSelection] = React.useState<{ preview: ProposalPreview; ids: readonly string[] } | null>(null);
  const [switchingTo, setSwitchingTo] = React.useState<string | null>(null);
  const [switchError, setSwitchError] = React.useState<string | null>(null);

  const cuts = cutSelection?.preview === preview ? cutSelection.ids : EMPTY_CUTS;
  const targetValue = switchingTo ?? (targets.includes(target) ? target : null);
  const busy = form.pending || switchingTo !== null;

  // A new preview (another target) starts without cuts, so the cut list drops its items.
  React.useEffect(() => {
    if (preview) toBookmark.set(preview.to_bookmark);
    for (const item of cutList.items) cutList.remove(item.key);
  }, [preview]);

  async function changeTarget(next: string | null) {
    if (next === null || next === target || busy) return;
    setSwitchingTo(next);
    setSwitchError(null);
    try {
      await navigate(withSearch(projectHref(path, "/proposals/new"), new URLSearchParams({ bookmark, target: next })));
    } catch (error) {
      setSwitchError(errorMessage(error));
    } finally {
      setSwitchingTo(null);
    }
  }

  function toggleCut(changeId: string) {
    if (!preview) return;
    const index = cuts.indexOf(changeId);
    if (index === -1) {
      cutList.append(changeId);
      setCutSelection({ preview, ids: [...cuts, changeId] });
    } else {
      cutList.remove(cutList.items[index].key);
      setCutSelection({ preview, ids: cuts.filter((id) => id !== changeId) });
    }
  }


  const failed = switchError !== null || form.error !== undefined || form.issues.length > 0;
  return (
    <form {...form.props} className="flex min-w-0 flex-col">
      {form.hidden}
      <input {...pathField.input({ type: "hidden" })} />
      <input {...bookmarkField.input({ type: "hidden" })} />
      <input {...toBookmark.input({ type: "hidden" })} />
      <input {...draft.checkbox()} hidden />
      {cutList.items.map((item) => <HiddenCut key={item.key} item={item} />)}
      <Card size="sm" className="gap-4 p-[18px]">
        <div className="flex flex-wrap items-baseline gap-2.5 text-caption">
          <div className="flex min-w-0 flex-wrap items-baseline gap-2">
            <span className="font-bold">From</span>
            <span className="break-all font-mono">{bookmark}</span>
          </div>
          <div className="flex min-w-0 items-baseline gap-2">
            <Label htmlFor="proposal-target" className="shrink-0 text-caption font-bold">Into</Label>
            <Select<string> value={targetValue} onValueChange={changeTarget} disabled={busy || targets.length === 0}>
              <SelectTrigger id="proposal-target" aria-label="Target bookmark" size="sm" className="min-w-0">
                <SelectValue placeholder="Choose a bookmark" className="font-mono text-caption" />
              </SelectTrigger>
              <SelectContent position="popper">
                {targets.map((name) => <SelectItem key={name} value={name} className="font-mono">{name}</SelectItem>)}
              </SelectContent>
            </Select>
          </div>
          <span role="status" className={cn(
            "text-caption",
            switchingTo || !preview ? "text-muted-foreground" : preview.conflicted ? "text-destructive" : "text-success",
          )}>
            {switchingTo ? "Checking for conflicts…" : preview ? (preview.conflicted ? "Conflicts detected" : "No conflicts detected") : null}
          </span>
        </div>
        {previewError && !switchingTo && <p role="alert" className="text-caption text-destructive">{previewError}</p>}

        {preview && <div className="flex flex-col overflow-hidden rounded-md border bg-muted">
          {preview.commits.map((commit, index) => {
            const cutBefore = index > 0 && cuts.includes(preview.commits[index - 1].change_id);
            const cut = cuts.includes(commit.change_id);
            return (
              <React.Fragment key={commit.commit_id}>
                <div className={cn("flex items-center gap-2.5 border-b px-3 py-2 text-caption last:border-b-0", cutBefore && "border-b-border")}>
                  <span aria-hidden className="font-mono">{index === 0 || cutBefore ? "◇" : "·"}</span>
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
                    onClick={() => toggleCut(commit.change_id)}
                    aria-pressed={cut}
                    className={cn(
                      "flex items-center gap-2 border-b px-3 py-1 text-[11px] text-muted-foreground focus-ring",
                      cut ? "bg-secondary text-foreground" : "hover:bg-secondary/60",
                    )}
                  >
                    <span aria-hidden className="h-px flex-1 bg-border" />
                    <span>{cut ? "✂ Merge group cut here · remove" : "✂ Add merge group cut point here (optional)"}</span>
                    <span aria-hidden className="h-px flex-1 bg-border" />
                  </button>
                )}
              </React.Fragment>
            );
          })}
        </div>}
        {preview && <p className="-mt-2 text-caption text-muted-foreground">
          {cuts.length === 0 ? "Merged as one group." : `Merged as ${cuts.length + 1} groups, oldest first.`}
        </p>}
        <FieldIssues field={cutList} />

        <div className="flex flex-col gap-1.5">
          <Label htmlFor={title.id}>Title</Label>
          <Input {...title.input({ maxLength: 200, required: true })} />
          <FieldIssues field={title} />
        </div>

        <div className="flex flex-col gap-1.5">
          <Label htmlFor={body.id}>Description</Label>
          <Textarea {...body.textarea({ rows: 4, maxLength: 20_000 })} />
          <FieldIssues field={body} />
        </div>

        <ClosesField list={closeList} />

        <div className="flex flex-wrap items-center gap-2 pt-1">
          <label className="me-auto flex items-center gap-2 text-caption">
            <Checkbox checked={draft.value} onCheckedChange={(checked) => draft.set(checked)} />
            Create as draft
          </label>
          <FormErrors form={form} className="min-w-0 flex-1 text-caption text-destructive" />
          {switchError && <p role="alert" className="min-w-0 flex-1 text-caption text-destructive">{switchError}</p>}
          <Button type="button" variant="secondary" render={<a href={projectHref(path, "/proposals")} />}>Cancel</Button>
          <Button type="submit" status={form.pending ? "loading" : failed ? "error" : undefined} disabled={!preview || busy}>
            Create proposal
          </Button>
        </div>
      </Card>
    </form>
  );
}

function HiddenCut({ item }: { item: ListItem<string> }) {
  const field = useField(item.fields);
  return <input {...field.input({ type: "hidden" })} />;
}
