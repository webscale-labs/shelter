"use client";

import { useEffect, useState } from "react";
import { navigate } from "@treatjs/client";
import { FormErrors, useField, useFieldArray, useForm, type ValueFields } from "@treatjs/react";
import { createIssue, relatedIssues, type IssueAnswerInput, type IssueField, type IssueTemplate, type RelatedIssue } from "$/issues";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogEyebrow, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { MarkdownEditor } from "@/components/ui/markdown-editor";
import { RadioGroup, RadioGroupCard } from "@/components/ui/radio-group";
import { Textarea } from "@/components/ui/textarea";
import { projectHref } from "@/lib/project-route";

const selectClass = "h-8 max-w-full rounded-md border border-border bg-background px-2 text-caption text-foreground focus-ring";

type Answer = string | boolean;
type Answers = Record<number, Answer>;

/** One empty answer for each field of `template`, in field order. */
function emptyAnswers(template: IssueTemplate) {
  return template.fields.map(({ order }) => ({ order, text: "", checked: false }));
}

export function CreateIssueDialog({ path, templates, initial, back }: { path: string; templates: IssueTemplate[]; initial?: string; back: string }) {
  const selected = templates.find((template) => template.key === initial);
  const [step, setStep] = useState(selected ? 2 : 1);
  const [open, setOpen] = useState(true);
  const first = selected ?? templates[0];
  const form = useForm(createIssue, { initial: { path, template: first.key, title: "", body: "", answers: emptyAnswers(first) } });
  const pathField = useField(form.fields.path);
  const type = useField(form.fields.template);
  const title = useField(form.fields.title);
  const body = useField(form.fields.body);
  const answers = useFieldArray(form.fields.answers);
  // The answers as the controls show them; the list items hold them for the submission.
  const [values, setValues] = useState<Answers>({});
  const template = templates.find((item) => item.key === type.value) ?? templates[0];
  const canReview = Boolean(title.value.trim()) && template.fields.every(({ order, required }) => {
    const value = values[order];
    return !required || (typeof value === "string" ? value.trim().length > 0 : value === true);
  });
  const labels = { bug: "Something isn’t working as expected", feature: "Suggest an improvement", question: "Get help with this project" };

  function close() {
    setOpen(false);
    void navigate(back);
  }

  const suggestedTitle = step === 3 && template.key === "question" ? title.value : "";
  const [suggestionResult, setSuggestionResult] = useState<{ title: string; items: RelatedIssue[] } | null>(null);
  useEffect(() => {
    if (!suggestedTitle) return;
    let active = true;
    void relatedIssues(path, suggestedTitle).then((items) => {
      if (active) setSuggestionResult({ title: suggestedTitle, items });
    }).catch(() => {
      if (active) setSuggestionResult(null);
    });
    return () => { active = false; };
  }, [path, suggestedTitle]);
  const suggestions = suggestionResult?.title === suggestedTitle ? suggestionResult.items : null;

  return (
    <Dialog open={open} onOpenChange={(next) => { if (!next && !form.pending) close(); }}>
      <DialogContent className="max-h-[calc(100dvh-2rem)] w-[calc(100%-2rem)] max-w-[480px] overflow-y-auto">
        <form {...form.props} onSubmit={(event) => {
          if (step !== 3) { event.preventDefault(); return; }
          form.props.onSubmit(event);
        }} className="flex flex-col gap-5">
          {form.hidden}
          <input {...pathField.input({ type: "hidden" })} />
          <input {...type.input({ type: "hidden" })} />
          {answers.items.map((item) => <AnswerInputs key={item.key} fields={item.fields} />)}
          {step !== 2 && <input {...title.input({ type: "hidden" })} />}
          <input {...body.input({ type: "hidden" })} />
          <DialogHeader>
            <DialogEyebrow>Step {step} of 3</DialogEyebrow>
            <DialogTitle>{step === 1 ? "Create an issue" : step === 2 ? template.formTitle : "Review your issue"}</DialogTitle>
            <DialogDescription>
              {step === 1 ? "What would you like to do? We’ll guide you through the rest."
                : step === 2 ? template.formIntro || "Share the details maintainers need to respond."
                  : "Check the details before posting to the project."}
            </DialogDescription>
          </DialogHeader>
          {step === 1 && (
            <RadioGroup value={type.value} aria-label="Issue type" onValueChange={(value) => {
              const next = templates.find((item) => item.key === value);
              if (next && value !== type.value) {
                type.set(value);
                for (const item of answers.items) answers.remove(item.key);
                for (const answer of emptyAnswers(next)) answers.append(answer);
                setValues({});
              }
            }}>
              {templates.map((item) => <RadioGroupCard key={item.key} value={item.key}
                title={item.key === "feature" ? "Request a feature" : item.name}
                description={labels[item.key as keyof typeof labels] ?? item.description} />)}
            </RadioGroup>
          )}
          {step === 2 && (
            <div className="flex flex-col gap-3">
              <label className="flex flex-col gap-1 text-label font-semibold" htmlFor={title.id}>Title
                <Input {...title.input({ maxLength: 160, required: true })} />
              </label>
              {answers.items.map((item, index) => {
                const field = template.fields[index];
                return field && <AnswerControl key={item.key} fields={item.fields} field={field}
                  onAnswer={(value) => setValues((current) => ({ ...current, [field.order]: value }))} />;
              })}
              <div className="flex flex-col gap-1">
                <label htmlFor="issue-description" className="text-label font-semibold">Additional context <span className="font-normal text-muted-foreground">(optional)</span></label>
                <MarkdownEditor id="issue-description" variant="comment" value={body.value} onChange={body.set} placeholder="Anything else to add?" />
              </div>
            </div>
          )}
          {step === 3 && (
            <div className="flex flex-col gap-3">
              {template.key === "question" && (
                <div className="flex flex-col gap-1 rounded-md border bg-secondary/40 p-3 text-caption">
                  <p className="text-label font-semibold">Check for an answer first</p>
                  <a className="underline" href={projectHref(path)} target="_blank" rel="noreferrer">Read the project README</a>
                  {suggestions?.map((item) => <a key={item.number} className="underline" href={projectHref(path, "/issues/[number]", { number: item.number })} target="_blank" rel="noreferrer">#{item.number} · {item.title}</a>)}
                  {suggestions?.length === 0 && <p className="text-muted-foreground">No related closed issues found.</p>}
                </div>
              )}
              <p className="break-words text-label font-semibold">{title.value}</p>
              {template.fields.filter((field) => values[field.order]).map((field) => (
                <div key={field.order} className="text-caption"><p className="font-semibold">{field.label}</p><p className="whitespace-pre-wrap break-words">{values[field.order] === true ? "Yes" : values[field.order]}</p></div>
              ))}
              {body.value.trim() && <p className="whitespace-pre-wrap break-words text-caption">{body.value}</p>}
              <FormErrors form={form} />
            </div>
          )}
          <DialogFooter className="flex flex-wrap items-center justify-between gap-2">
            <span className="text-caption text-muted-foreground">{step === 1 ? "Next: describe the issue" : step === 2 ? "Next: review and submit" : "Ready to post?"}</span>
            <div className="flex gap-2">
              <Button type="button" variant="secondary" disabled={form.pending} onClick={() => step === 1 ? close() : setStep(step - 1)}>{step === 1 ? "Cancel" : "Back"}</Button>
              {step === 3 ? <Button key="submit" type="submit" variant="primary" disabled={form.pending}>Create issue</Button>
                : <Button key="continue" type="button" variant="primary" disabled={step === 2 && !canReview} onClick={() => setStep(step + 1)}>Continue</Button>}
            </div>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

type AnswerFields = ValueFields<IssueAnswerInput>;

/** The hidden inputs of an answer, which a submission without JavaScript sends. */
function AnswerInputs({ fields }: { fields: AnswerFields }) {
  const order = useField(fields.order);
  const text = useField(fields.text);
  const checked = useField(fields.checked);
  return (
    <>
      <input {...order.input({ type: "hidden" })} />
      <input {...text.input({ type: "hidden" })} />
      <input {...checked.checkbox()} hidden />
    </>
  );
}

/** The control of the answer to `field`, which reports each change to `onAnswer`. */
function AnswerControl({ fields, field, onAnswer }: { fields: AnswerFields; field: IssueField; onAnswer: (value: Answer) => void }) {
  const text = useField(fields.text);
  const checked = useField(fields.checked);
  return (
    <CustomField field={field} value={field.kind === "checkbox" ? checked.value : text.value} onChange={(value) => {
      if (typeof value === "boolean") checked.set(value);
      else text.set(value);
      onAnswer(value);
    }} />
  );
}

function CustomField({ field, value, onChange }: { field: IssueField; value: string | boolean | undefined; onChange: (value: string | boolean) => void }) {
  const id = `issue-field-${field.order}`;
  const description = field.description ? `${id}-description` : undefined;
  const text = typeof value === "string" ? value : "";
  return (
    <div className="flex flex-col gap-1">
      <label htmlFor={id} className="flex items-center gap-2 text-label font-semibold">
        {field.kind === "checkbox" && <input type="checkbox" id={id} checked={value === true} required={field.required} aria-describedby={description} onChange={(event) => onChange(event.target.checked)} />}
        {field.label}{!field.required && <span className="font-normal text-muted-foreground">(optional)</span>}
      </label>
      {field.description && <p id={description} className="text-caption text-muted-foreground">{field.description}</p>}
      {field.kind === "long_text" && <Textarea id={id} value={text} aria-describedby={description} required={field.required} onChange={(event) => onChange(event.target.value)} />}
      {field.kind === "short_text" && <Input id={id} value={text} aria-describedby={description} required={field.required} onChange={(event) => onChange(event.target.value)} />}
      {field.kind === "select" && (
        <select id={id} value={text} className={selectClass} aria-describedby={description} required={field.required} onChange={(event) => onChange(event.target.value)}>
          <option value="">Select an option</option>
          {field.options.map((option) => <option key={option}>{option}</option>)}
        </select>
      )}
    </div>
  );
}
