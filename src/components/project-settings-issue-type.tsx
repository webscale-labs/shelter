"use client";

import { useRef, useState } from "react";
import { FormErrors, useField, useForm } from "@treatjs/vite/forms";
import type { FormFieldType } from "$/enums";
import { saveProjectIssueType } from "$/settings";
import type { SettingsIssueType } from "$/settings_issue_types";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { Switch } from "@/components/ui/switch";
import { Textarea } from "@/components/ui/textarea";
import { projectHref } from "@/lib/project-route";
import fieldDots from "./settings-field-dots.svg?url";

const kinds = {
  short_text: "Short text",
  long_text: "Long text",
  select: "Select",
  checkbox: "Checkbox",
} satisfies Record<FormFieldType, string>;

const selectClass = "h-8 min-w-0 max-w-full rounded-sm border border-input bg-background px-2.5 text-label focus-ring";
const editGrid = "grid grid-cols-[auto_minmax(0,1fr)_auto_auto] items-center gap-x-2 gap-y-1 sm:grid-cols-[16px_minmax(0,2fr)_minmax(6rem,1fr)_4rem_1.75rem] sm:gap-x-3";

interface DraftField {
  id: number;
  label: string;
  description: string;
  required: boolean;
  kind: FormFieldType;
  optionsText: string;
}

export function IssueTypeEditor({ path, projectId, template, availableLabels }: {
  path: string;
  projectId: string;
  template?: SettingsIssueType;
  availableLabels: string[];
}) {
  const back = projectHref(path, "settings", "issue-types");
  const [drafts, setDrafts] = useState<DraftField[]>(() => (template?.fields ?? []).map((field, index) => ({
    id: index, label: field.label, description: field.description ?? "", required: field.required,
    kind: field.kind, optionsText: field.options.join("\n"),
  })));
  const counter = useRef(drafts.length);
  const dragging = useRef<number | null>(null);
  const [details, setDetails] = useState<number | null>(null);
  const [labelDraft, setLabelDraft] = useState("");
  const form = useForm(saveProjectIssueType, {
    initial: {
      path, projectId, key: template?.key ?? "", name: template?.name ?? "", description: template?.description ?? "",
      formTitle: template?.formTitle ?? "", formIntro: template?.formIntro ?? "", fieldsJson: JSON.stringify(serializeFields(drafts)),
      labelsJson: JSON.stringify(template?.labels ?? []),
    }
  });
  const pathField = useField(form.fields.path);
  const project = useField(form.fields.projectId);
  const keyField = useField(form.fields.key);
  const name = useField(form.fields.name);
  const description = useField(form.fields.description);
  const title = useField(form.fields.formTitle);
  const intro = useField(form.fields.formIntro);
  const fields = useField(form.fields.fieldsJson);
  const labelsField = useField(form.fields.labelsJson);
  const labels: string[] = JSON.parse(labelsField.value) as string[];

  function update(next: DraftField[]) {
    setDrafts(next);
    fields.set(JSON.stringify(serializeFields(next)));
  }

  function patch(id: number, next: Partial<DraftField>) {
    // `drafts` can lag a quick keystroke behind the click of Save, so patch against the
    // store's fields JSON: its value is the last update, and its items stay in order.
    type StoredField = Omit<DraftField, "id" | "optionsText"> & { options: string[] };
    const current: DraftField[] = (JSON.parse(fields.value) as StoredField[]).map((field, index) => ({
      id: drafts[index]?.id ?? index, ...field, optionsText: field.options.join("\n"),
    }));
    update(current.map((field) => field.id === id ? { ...field, ...next } : field));
  }

  function move(id: number, to: number) {
    const from = drafts.findIndex((field) => field.id === id);
    if (from < 0 || to < 0 || to >= drafts.length || from === to) return;
    const reordered = drafts.slice();
    const [field] = reordered.splice(from, 1);
    reordered.splice(to, 0, field);
    update(reordered);
  }

  function addLabel() {
    const next = labelDraft.trim();
    if (next && !labels.includes(next) && labels.length < 12) {
      labelsField.set(JSON.stringify([...labels, next]));
      setLabelDraft("");
    }
  }

  return (
    <div className="flex min-w-0 flex-col gap-4">
      <Button variant="link" className="self-start" render={<a href={back} />}>‹ Issue types</Button>
      <form {...form.props} className="flex min-w-0 flex-col gap-4">
        {form.hidden}
        <input {...pathField.input({ type: "hidden" })} />
        <input {...project.input({ type: "hidden" })} />
        <input {...keyField.input({ type: "hidden" })} />
        <input {...fields.input({ type: "hidden" })} />
        <input {...labelsField.input({ type: "hidden" })} />
        <div className="grid min-w-0 items-start gap-4 xl:grid-cols-[minmax(0,1fr)_minmax(17rem,340px)]">
          <div className="flex min-w-0 flex-col gap-4">
            <Card className="gap-3.5 p-4 lg:p-[18px]">
              <div>
                <h2 className="break-words font-semibold">{name.value || "New issue type"}</h2>
                <p className="text-caption text-muted-foreground">Name and description appear in the type picker when someone opens a new issue.</p>
              </div>
              <div className="grid min-w-0 gap-3 sm:grid-cols-2">
                <label className="flex min-w-0 flex-col gap-1.5 text-caption font-semibold" htmlFor={name.id}>
                  Name
                  <Input {...name.input({ required: true, maxLength: 80 })} className="font-normal" />
                </label>
                <div className="row-start-3 flex min-w-0 flex-col gap-1.5 sm:row-start-auto">
                  <label htmlFor="issue-type-label-entry" className="flex flex-wrap items-center justify-between gap-1 text-caption font-semibold">
                    Default labels <span className="font-normal text-muted-foreground">Added to every new issue of this type</span>
                  </label>
                  <div className="flex min-h-8 min-w-0 flex-wrap items-center gap-1 rounded-sm border border-input bg-background px-2 py-0.5">
                    {labels.map((label) => (
                      <Badge key={label} size="sm" className="max-w-full" render={<button type="button" aria-label={`Remove label ${label}`}
                        onClick={() => labelsField.set(JSON.stringify(labels.filter((item) => item !== label)))} />}>
                        {label} ×
                      </Badge>
                    ))}
                    <input id="issue-type-label-entry" list="issue-type-label-options" value={labelDraft} maxLength={64}
                      className="min-w-20 flex-1 bg-transparent px-1 text-label outline-none" placeholder="Add label…"
                      onChange={(event) => setLabelDraft(event.target.value)} onKeyDown={(event) => {
                        if (event.key === "Enter") { event.preventDefault(); addLabel(); }
                      }} />
                    <datalist id="issue-type-label-options">
                      {availableLabels.filter((label) => !labels.includes(label)).map((label) => <option key={label} value={label} />)}
                    </datalist>
                    {labelDraft.trim() && <Button type="button" size="sm" variant="ghost" onClick={addLabel}>Add</Button>}
                  </div>
                </div>
                <label className="flex min-w-0 flex-col gap-1.5 text-caption font-semibold sm:col-span-2" htmlFor={description.id}>
                  Description
                  <Input {...description.input({ maxLength: 240 })} className="font-normal" />
                </label>
                <label className="flex min-w-0 flex-col gap-1.5 text-caption font-semibold" htmlFor={title.id}>
                  Form title
                  <Input {...title.input({ required: true, maxLength: 120 })} className="font-normal" />
                </label>
                <label className="flex min-w-0 flex-col gap-1.5 text-caption font-semibold" htmlFor={intro.id}>
                  <span className="flex justify-between gap-1">Form intro <span className="font-normal text-muted-foreground">Optional</span></span>
                  <Input {...intro.input({ maxLength: 500 })} className="font-normal" />
                </label>
              </div>
            </Card>
            <Card className="gap-3.5 p-4 lg:p-[18px]">
              <div>
                <h2 className="font-semibold">Form fields</h2>
                <p className="text-caption text-muted-foreground">Shown in this order on the issue form. Drag a handle or use its menu to reorder.</p>
              </div>
              <div className="min-w-0 overflow-hidden rounded-md border">
                <div aria-hidden className={`${editGrid} hidden bg-secondary px-3 py-2 text-caption sm:grid`}>
                  <span /><span>Field label</span><span>Type</span><span>Required</span>
                </div>
                <div className={`${editGrid} border-b px-3 py-2 text-caption`}>
                  <span />
                  <span className="font-semibold">Title</span>
                  <span className="text-muted-foreground">Short text</span>
                  <span className="text-muted-foreground">Required</span>
                </div>
                {drafts.map((field, index) => (
                  <div key={field.id} className="border-b last:border-b-0" onDragOver={(event) => {
                    if (dragging.current !== null) { event.preventDefault(); event.dataTransfer.dropEffect = "move"; }
                  }} onDrop={(event) => {
                    if (dragging.current === null) return;
                    event.preventDefault();
                    move(dragging.current, index);
                    dragging.current = null;
                  }}>
                    <div className={`${editGrid} px-3 py-2`}>
                      <span draggable className="row-span-2 flex h-8 w-4 cursor-grab flex-col items-center justify-center gap-[3px] active:cursor-grabbing sm:row-span-1"
                        title="Drag to reorder" onDragStart={(event) => {
                          dragging.current = field.id;
                          event.dataTransfer.setData("text/plain", String(field.id));
                          event.dataTransfer.effectAllowed = "move";
                        }} onDragEnd={() => { dragging.current = null; }}>
                        <img aria-hidden alt="" src={fieldDots} width={9} height={3} /><img aria-hidden alt="" src={fieldDots} width={9} height={3} /><img aria-hidden alt="" src={fieldDots} width={9} height={3} />
                      </span>
                      <Input aria-label={`Field ${index + 1} label`} placeholder="Field label" value={field.label} maxLength={100}
                        onChange={(event) => patch(field.id, { label: event.target.value })} />
                      <select aria-label={`Field ${index + 1} type`} value={field.kind} className={`${selectClass} col-start-2 row-start-2 sm:col-start-auto sm:row-start-auto`}
                        onChange={(event) => patch(field.id, { kind: event.target.value as FormFieldType })}>
                        {Object.entries(kinds).map(([value, label]) => <option key={value} value={value}>{label}</option>)}
                      </select>
                      <div className="col-start-3 row-span-2 row-start-1 flex flex-col items-center gap-0.5 sm:col-start-auto sm:row-span-1 sm:row-start-auto sm:items-start">
                        <Switch aria-label={`Field ${index + 1} required`} checked={field.required} onCheckedChange={(required) => patch(field.id, { required })} />
                        <span className="text-caption text-muted-foreground sm:hidden">Required</span>
                      </div>
                      <DropdownMenu>
                        <DropdownMenuTrigger render={<Button type="button" size="icon-sm" variant="secondary" aria-label={`Field ${index + 1} actions`} className="col-start-4 row-span-2 row-start-1 sm:col-start-auto sm:row-span-1 sm:row-start-auto" />}>•••</DropdownMenuTrigger>
                        <DropdownMenuContent align="end">
                          <DropdownMenuItem onClick={() => setDetails(details === field.id ? null : field.id)}>{details === field.id ? "Hide details" : "Edit details"}</DropdownMenuItem>
                          <DropdownMenuItem disabled={index === 0} onClick={() => move(field.id, index - 1)}>Move up</DropdownMenuItem>
                          <DropdownMenuItem disabled={index + 1 === drafts.length} onClick={() => move(field.id, index + 1)}>Move down</DropdownMenuItem>
                          <DropdownMenuSeparator />
                          <DropdownMenuItem onClick={() => update(drafts.filter((item) => item.id !== field.id))}>Remove field</DropdownMenuItem>
                        </DropdownMenuContent>
                      </DropdownMenu>
                    </div>
                    {(details === field.id || field.kind === "select") && (
                      <div className="grid gap-2 px-4 pb-3 sm:grid-cols-2">
                        {details === field.id && (
                          <label className="flex flex-col gap-1 text-caption">Description (optional)
                            <Input value={field.description} maxLength={500} onChange={(event) => patch(field.id, { description: event.target.value })} />
                          </label>
                        )}
                        {field.kind === "select" && (
                          <label className="flex flex-col gap-1 text-caption">Options, one per line
                            <Textarea value={field.optionsText} onChange={(event) => patch(field.id, { optionsText: event.target.value })} />
                          </label>
                        )}
                      </div>
                    )}
                  </div>
                ))}
              </div>
              <div className="flex flex-wrap items-center gap-3">
                <Button type="button" variant="secondary" size="lg" className="max-sm:w-full" disabled={drafts.length >= 24} onClick={() => {
                  update([...drafts, { id: counter.current++, label: "", description: "", kind: "short_text", required: false, optionsText: "" }]);
                }}>+ Add field</Button>
                <p className="text-caption text-muted-foreground">Short text · Long text · Select (with options) · Checkbox</p>
              </div>
            </Card>
          </div>
          <Card className="min-w-0 gap-3 p-4 lg:p-[18px]">
            <div><h2 className="font-semibold">Preview</h2><p className="text-caption text-muted-foreground">Step 2 of New issue, as reporters will see it.</p></div>
            <div className="flex flex-col gap-3 rounded-md border bg-secondary p-3.5" aria-label="Issue form preview">
              <div>
                <p className="break-words text-caption uppercase text-muted-foreground">Step 2 of 3 · {name.value || "New issue"}</p>
                <h3 className="break-words text-label font-semibold">{title.value || "Form title"}</h3>
                {intro.value && <p className="break-words text-caption text-muted-foreground">{intro.value}</p>}
              </div>
              <label className="flex flex-col gap-1 text-caption font-semibold">Title<input className={`${selectClass} bg-card`} disabled /></label>
              {drafts.map((field) => (
                <label key={field.id} className="flex min-w-0 flex-col gap-1 break-words text-caption font-semibold">
                  <span>{field.label || "Field label"}{!field.required && <span className="font-normal text-muted-foreground"> (optional)</span>}</span>
                  {field.description && <span className="font-normal text-muted-foreground">{field.description}</span>}
                  {field.kind === "long_text" ? <textarea className="min-h-12 rounded-sm border bg-card" disabled /> :
                    field.kind === "checkbox" ? <Checkbox disabled /> :
                      field.kind === "select" ? <select disabled className={`${selectClass} bg-card`}><option>Select an option</option></select> :
                        <input className={`${selectClass} bg-card`} disabled />}
                </label>
              ))}
            </div>
            {labels.length > 0 && <div className="flex flex-wrap items-center gap-1 text-caption text-muted-foreground">Adds labels {labels.map((label) => <Badge key={label} size="sm">{label}</Badge>)}</div>}
          </Card>
        </div>
        <FormErrors form={form} />
        <div className="flex justify-end gap-2 max-sm:sticky max-sm:bottom-0 max-sm:z-10 max-sm:border-t max-sm:bg-background max-sm:py-3">
          <Button size="lg" className="max-sm:flex-1" variant="secondary" render={<a href={back} />}>Cancel</Button>
          <Button size="lg" className="max-sm:flex-1" type="submit" disabled={form.pending}>Save changes</Button>
        </div>
      </form>
    </div>
  );
}

function serializeFields(fields: DraftField[]) {
  return fields.map(({ label, description, required, kind, optionsText }) => ({
    label, description, required, kind,
    options: kind === "select" ? optionsText.split("\n").map((option) => option.trim()).filter(Boolean) : [],
  }));
}
