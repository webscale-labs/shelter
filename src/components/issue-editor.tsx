"use client";

import { FormErrors, useField, useForm } from "@treatjs/react";
import { editIssue, type EditIssueForm } from "$/issues";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { MarkdownEditor } from "@/components/ui/markdown-editor";

export function IssueEditor({ initial, cancelHref }: { initial: EditIssueForm; cancelHref: string }) {
  const form = useForm(editIssue, { key: `edit-issue#${initial.path}#${initial.number}`, initial });
  const path = useField(form.fields.path);
  const number = useField(form.fields.number);
  const title = useField(form.fields.title);
  const body = useField(form.fields.body);
  return (
    <form {...form.props} className="flex min-w-0 flex-col gap-4">
      {form.hidden}
      <input {...path.input({ type: "hidden" })} />
      <input {...number.input({ type: "hidden" })} />
      <div className="flex flex-col gap-1.5">
        <label htmlFor="issue-title" className="text-label font-bold">Title</label>
        <Input {...title.input({ required: true })} id="issue-title" disabled={form.pending} />
      </div>
      <div className="flex min-w-0 flex-col gap-1.5">
        <label htmlFor="issue-description" className="text-label font-bold">Description</label>
        <input {...body.input({ type: "hidden" })} />
        <MarkdownEditor id="issue-description" variant="comment" value={body.value} onChange={body.set} placeholder="Describe the issue…" />
      </div>
      <FormErrors form={form} />
      <div className="flex flex-wrap justify-end gap-2">
        <Button variant="secondary" render={<a href={cancelHref} />}>Cancel</Button>
        <Button type="submit" variant="primary" disabled={form.pending || !title.value.trim()}>Save changes</Button>
      </div>
    </form>
  );
}
