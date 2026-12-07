"use client";

import { type RefObject, useRef, useState } from "react";
import { FormErrors, type ListItem, type ListView, useField, useFieldArray, useForm } from "@treatjs/react";
import type { FormFieldType } from "$/enums";
import { saveProjectIssueType } from "$/settings";
import type { IssueFieldInput, SettingsIssueType } from "$/settings_issue_types";
import { FieldIssues } from "@/components/field-issues";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { Switch } from "@/components/ui/switch";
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

const newField: IssueFieldInput = { label: "", description: "", required: false, kind: "short_text", options: [] };

export function IssueTypeEditor({ path, projectId, template, availableLabels }: {
  path: string;
  projectId: string;
  template?: SettingsIssueType;
  availableLabels: string[];
}) {
  const back = `${projectHref(path, "/settings")}#issue-types`;
  const form = useForm(saveProjectIssueType, {
    initial: {
      path, projectId, key: template?.key ?? "", name: template?.name ?? "", description: template?.description ?? "",
      formTitle: template?.formTitle ?? "", formIntro: template?.formIntro ?? "",
      fields: (template?.fields ?? []).map(({ label, description, required, kind, options }) => ({ label, description: description ?? "", required, kind, options })),
      labels: template?.labels ?? [],
    }
  });
  const pathField = useField(form.fields.path);
  const project = useField(form.fields.projectId);
  const keyField = useField(form.fields.key);
  const name = useField(form.fields.name);
  const description = useField(form.fields.description);
  const title = useField(form.fields.formTitle);
  const intro = useField(form.fields.formIntro);
  const fields = useFieldArray(form.fields.fields);
  const labelList = useFieldArray(form.fields.labels);
  // The label names in list order, for the chips, duplicates, and suggestions.
  const [labels, setLabels] = useState<string[]>(() => template?.labels ?? []);
  const dragging = useRef<string | null>(null);
  const [details, setDetails] = useState<string | null>(null);
  const [labelDraft, setLabelDraft] = useState("");

  function addLabel() {
    const next = labelDraft.trim();
    if (next && !labels.includes(next) && labels.length < 12) {
      labelList.append(next);
      setLabels([...labels, next]);
      setLabelDraft("");
    }
  }

  function removeLabel(index: number) {
    labelList.remove(labelList.items[index].key);
    setLabels(labels.filter((_, at) => at !== index));
  }

  return (
    <div className="flex min-w-0 flex-col gap-4">
      <Button variant="link" className="self-start" render={<a href={back} />}>‹ Issue types</Button>
      <form {...form.props} className="flex min-w-0 flex-col gap-4">
        {form.hidden}
        <input {...pathField.input({ type: "hidden" })} />
        <input {...project.input({ type: "hidden" })} />
        <input {...keyField.input({ type: "hidden" })} />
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
                  <FieldIssues field={name} />
                </label>
                <div className="row-start-3 flex min-w-0 flex-col gap-1.5 sm:row-start-auto">
                  <label htmlFor="issue-type-label-entry" className="flex flex-wrap items-center justify-between gap-1 text-caption font-semibold">
                    Default labels <span className="font-normal text-muted-foreground">Added to every new issue of this type</span>
                  </label>
                  <div className="flex min-h-8 min-w-0 flex-wrap items-center gap-1 rounded-sm border border-input bg-background px-2 py-0.5">
                    {labelList.items.map((item, index) => (
                      <LabelChip key={item.key} item={item} onRemove={() => removeLabel(index)} />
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
                  <FieldIssues field={labelList} />
                </div>
                <label className="flex min-w-0 flex-col gap-1.5 text-caption font-semibold sm:col-span-2" htmlFor={description.id}>
                  Description
                  <Input {...description.input({ maxLength: 240 })} className="font-normal" />
                  <FieldIssues field={description} />
                </label>
                <label className="flex min-w-0 flex-col gap-1.5 text-caption font-semibold" htmlFor={title.id}>
                  Form title
                  <Input {...title.input({ required: true, maxLength: 120 })} className="font-normal" />
                  <FieldIssues field={title} />
                </label>
                <label className="flex min-w-0 flex-col gap-1.5 text-caption font-semibold" htmlFor={intro.id}>
                  <span className="flex justify-between gap-1">Form intro <span className="font-normal text-muted-foreground">Optional</span></span>
                  <Input {...intro.input({ maxLength: 500 })} className="font-normal" />
                  <FieldIssues field={intro} />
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
                {fields.items.map((item, index) => (
                  <div key={item.key} className="border-b last:border-b-0" onDragOver={(event) => {
                    if (dragging.current !== null) { event.preventDefault(); event.dataTransfer.dropEffect = "move"; }
                  }} onDrop={(event) => {
                    if (dragging.current === null) return;
                    event.preventDefault();
                    fields.move(dragging.current, index);
                    dragging.current = null;
                  }}>
                    <FieldRow item={item} index={index} fields={fields} dragging={dragging}
                      details={details === item.key} onToggleDetails={() => setDetails(details === item.key ? null : item.key)} />
                  </div>
                ))}
              </div>
              <FieldIssues field={fields} />
              <div className="flex flex-wrap items-center gap-3">
                <Button type="button" variant="secondary" size="lg" className="max-sm:w-full" disabled={fields.items.length >= 24} onClick={() => fields.append(newField)}>
                  + Add field
                </Button>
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
              {fields.items.map((item) => <PreviewField key={item.key} item={item} />)}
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

function LabelChip({ item, onRemove }: { item: ListItem<string, string>; onRemove: () => void }) {
  const label = useField(item.fields);
  return (
    <>
      <input {...label.input({ type: "hidden" })} />
      <Badge size="sm" className="max-w-full" render={<button type="button" aria-label={`Remove label ${label.value}`} onClick={onRemove} />}>
        {label.value} ×
      </Badge>
    </>
  );
}

function FieldRow({ item, index, fields, dragging, details, onToggleDetails }: {
  item: ListItem<IssueFieldInput, IssueFieldInput>;
  index: number;
  fields: ListView<IssueFieldInput, IssueFieldInput>;
  dragging: RefObject<string | null>;
  details: boolean;
  onToggleDetails: () => void;
}) {
  const label = useField(item.fields.label);
  const description = useField(item.fields.description);
  const required = useField(item.fields.required);
  const kind = useField(item.fields.kind);
  const options = useFieldArray(item.fields.options);
  const select = kind.value === "select";

  return (
    <>
      <input {...required.checkbox()} hidden />
      {!details && <input {...description.input({ type: "hidden" })} />}
      <div className={`${editGrid} px-3 py-2`}>
        <span draggable className="row-span-2 flex h-8 w-4 cursor-grab flex-col items-center justify-center gap-[3px] active:cursor-grabbing sm:row-span-1"
          title="Drag to reorder" onDragStart={(event) => {
            dragging.current = item.key;
            event.dataTransfer.setData("text/plain", item.key);
            event.dataTransfer.effectAllowed = "move";
          }} onDragEnd={() => { dragging.current = null; }}>
          <img aria-hidden alt="" src={fieldDots} width={9} height={3} /><img aria-hidden alt="" src={fieldDots} width={9} height={3} /><img aria-hidden alt="" src={fieldDots} width={9} height={3} />
        </span>
        <Input {...label.input({ "aria-label": `Field ${index + 1} label`, placeholder: "Field label", maxLength: 100 })} />
        <select {...kind.select({ "aria-label": `Field ${index + 1} type`, className: `${selectClass} col-start-2 row-start-2 sm:col-start-auto sm:row-start-auto` })}>
          {Object.entries(kinds).map(([value, text]) => <option key={value} value={value}>{text}</option>)}
        </select>
        <div className="col-start-3 row-span-2 row-start-1 flex flex-col items-center gap-0.5 sm:col-start-auto sm:row-span-1 sm:row-start-auto sm:items-start">
          <Switch aria-label={`Field ${index + 1} required`} checked={required.value} onCheckedChange={(checked) => required.set(checked)} />
          <span className="text-caption text-muted-foreground sm:hidden">Required</span>
        </div>
        <DropdownMenu>
          <DropdownMenuTrigger render={<Button type="button" size="icon-sm" variant="secondary" aria-label={`Field ${index + 1} actions`} className="col-start-4 row-span-2 row-start-1 sm:col-start-auto sm:row-span-1 sm:row-start-auto" />}>•••</DropdownMenuTrigger>
          <DropdownMenuContent align="end">
            <DropdownMenuItem onClick={onToggleDetails}>{details ? "Hide details" : "Edit details"}</DropdownMenuItem>
            <DropdownMenuItem disabled={index === 0} onClick={() => fields.move(item.key, index - 1)}>Move up</DropdownMenuItem>
            <DropdownMenuItem disabled={index + 1 === fields.items.length} onClick={() => fields.move(item.key, index + 1)}>Move down</DropdownMenuItem>
            <DropdownMenuSeparator />
            <DropdownMenuItem onClick={() => fields.remove(item.key)}>Remove field</DropdownMenuItem>
          </DropdownMenuContent>
        </DropdownMenu>
      </div>
      <div className="px-4">
        <FieldIssues field={label} />
      </div>
      {(details || select) && (
        <div className="grid gap-2 px-4 pb-3 sm:grid-cols-2">
          {details && (
            <label className="flex flex-col gap-1 text-caption">Description (optional)
              <Input {...description.input({ maxLength: 500 })} />
              <FieldIssues field={description} />
            </label>
          )}
          {select && (
            <div className="flex flex-col gap-1 text-caption">
              <span>Options</span>
              {options.items.map((option, at) => (
                <OptionInput key={option.key} item={option} position={at + 1} onRemove={() => options.remove(option.key)} />
              ))}
              <Button type="button" size="sm" variant="ghost" className="self-start" onClick={() => options.append("")}>+ Add option</Button>
              <FieldIssues field={options} />
            </div>
          )}
        </div>
      )}
      {!select && options.items.map((option) => <HiddenOption key={option.key} item={option} />)}
    </>
  );
}

function OptionInput({ item, position, onRemove }: { item: ListItem<string, string>; position: number; onRemove: () => void }) {
  const option = useField(item.fields);
  return (
    <div className="flex flex-col gap-1">
      <div className="flex items-center gap-1">
        <Input {...option.input({ "aria-label": `Option ${position}`, placeholder: "Option", maxLength: 100 })} />
        <Button type="button" size="icon-sm" variant="ghost" aria-label={`Remove option ${position}`} onClick={onRemove}>×</Button>
      </div>
      <FieldIssues field={option} />
    </div>
  );
}

function HiddenOption({ item }: { item: ListItem<string, string> }) {
  const option = useField(item.fields);
  return <input {...option.input({ type: "hidden" })} />;
}

function PreviewField({ item }: { item: ListItem<IssueFieldInput, IssueFieldInput> }) {
  const label = useField(item.fields.label);
  const description = useField(item.fields.description);
  const required = useField(item.fields.required);
  const kind = useField(item.fields.kind);
  return (
    <label className="flex min-w-0 flex-col gap-1 break-words text-caption font-semibold">
      <span>{label.value || "Field label"}{!required.value && <span className="font-normal text-muted-foreground"> (optional)</span>}</span>
      {description.value && <span className="font-normal text-muted-foreground">{description.value}</span>}
      {kind.value === "long_text" ? <textarea className="min-h-12 rounded-sm border bg-card" disabled /> :
        kind.value === "checkbox" ? <Checkbox disabled /> :
          kind.value === "select" ? <select disabled className={`${selectClass} bg-card`}><option>Select an option</option></select> :
            <input className={`${selectClass} bg-card`} disabled />}
    </label>
  );
}
