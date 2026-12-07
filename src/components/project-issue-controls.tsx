"use client";

import { useEffect, useId, useRef, useState } from "react";
import { navigate } from "@treatjs/client";
import { FormErrors, useField, useForm } from "@treatjs/react";
import { changeIssueState, commentOnIssue, createIssue, relatedIssues, voteOnIssue, type IssueField, type IssueLabel, type IssueQuery, type IssueSummary, type IssueTemplate, type RelatedIssue } from "$/issues";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogEyebrow, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { MarkdownEditor } from "@/components/ui/markdown-editor";
import { RadioGroup, RadioGroupCard } from "@/components/ui/radio-group";
import { Textarea } from "@/components/ui/textarea";
import { Upvote } from "@/components/ui/upvote";
import { projectHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

const selectClass = "h-8 max-w-full rounded-md border border-border bg-background px-2 text-caption text-foreground focus-ring";

export function IssueFilters({ base, query, labels, authors }: { base: string; query: IssueQuery; labels: IssueLabel[]; authors: string[] }) {
  return (
    <form action={base} method="get" className="flex flex-wrap items-center gap-2"
      onChange={(event) => event.currentTarget.requestSubmit()}>
      {query.state === "closed" && <input type="hidden" name="state" value="closed" />}
      {query.search && <input type="hidden" name="q" value={query.search} />}
      <select name="label" aria-label="Filter by label" defaultValue={query.label} className={selectClass}>
        <option value="">Label</option>
        {query.label && !labels.some((label) => label.name === query.label) && <option>{query.label}</option>}
        {labels.map((label) => <option key={label.name}>{label.name}</option>)}
      </select>
      <select name="author" aria-label="Filter by author" defaultValue={query.author} className={selectClass}>
        <option value="">Author</option>
        {query.author && !authors.includes(query.author) && <option>{query.author}</option>}
        {authors.map((author) => <option key={author}>{author}</option>)}
      </select>
      <select name="sort" aria-label="Sort issues" defaultValue={query.sort} className={selectClass}>
        {query.search && <option value="relevance">Sort: Relevance</option>}
        <option value="votes">Sort: Most votes</option>
        <option value="newest">Sort: Newest</option>
        <option value="oldest">Sort: Oldest</option>
        <option value="replies">Sort: Most replies</option>
      </select>
      <noscript><Button size="sm" type="submit" variant="secondary">Apply filters</Button></noscript>
    </form>
  );
}

export function IssueVote({
  path,
  item,
  size,
  className,
  formKey,
}: {
  path: string;
  item: Pick<IssueSummary, "number" | "votes" | "voted">;
  size?: "sm" | "default";
  className?: string;
  formKey?: string;
}) {
  const uid = useId();
  const form = useForm(voteOnIssue, {
    key: `${path}#${item.number}#${formKey ?? uid}#${item.voted ? "voted" : "plain"}`,
    initial: { path, number: item.number, voted: !item.voted },
  });
  const pathField = useField(form.fields.path);
  const number = useField(form.fields.number);
  const voted = useField(form.fields.voted);
  return (
    <form {...form.props} className="shrink-0" aria-label={`Vote on issue ${item.number}`}>
      {form.hidden}
      <input {...pathField.input({ type: "hidden" })} />
      <input {...number.input({ type: "hidden" })} />
      <input {...voted.checkbox()} hidden />
      <span className={cn("contents", className)}>
        <Upvote type="button" pressed={item.voted} count={item.votes - Number(item.voted)} disabled={form.pending}
          size={size}
          onPressedChange={() => { void form.submit(); }} />
      </span>
      <FormErrors form={form} />
    </form>
  );
}

export function IssueStateButton({
  path,
  number,
  closed,
  formKey,
}: {
  path: string;
  number: number;
  closed: boolean;
  formKey?: string;
}) {
  const uid = useId();
  const form = useForm(changeIssueState, {
    key: `${formKey ?? uid}#${closed ? "closed" : "open"}`,
    initial: { path, number, closed: !closed },
  });
  const pathField = useField(form.fields.path);
  const numberField = useField(form.fields.number);
  const closedField = useField(form.fields.closed);
  return (
    <form {...form.props} className="shrink-0">
      {form.hidden}
      <input {...pathField.input({ type: "hidden" })} />
      <input {...numberField.input({ type: "hidden" })} />
      <input {...closedField.checkbox()} hidden />
      <Button type="submit" className="h-9 px-3.5" variant="secondary" disabled={form.pending}>{closed ? "Reopen" : "Close issue"}</Button>
      <FormErrors form={form} />
    </form>
  );
}

/**
 * The detail page's reply composer. The reply form is `#reply`, so the pinned phone bar can jump
 * to it and focus the textarea; close/reopen sits outside the form and submits its own action.
 */
export function IssueCommentForm({
  path,
  number,
  closed,
  canChangeState,
  mobile = false,
}: {
  path: string;
  number: number;
  closed: boolean;
  canChangeState: boolean;
  mobile?: boolean;
}) {
  const form = useForm(commentOnIssue, { initial: { path, number, body: "" } });
  const textarea = useRef<HTMLTextAreaElement>(null);
  useEffect(() => {
    const focus = () => {
      if (location.hash === "#reply") textarea.current?.focus({ preventScroll: true });
    };
    focus();
    window.addEventListener("hashchange", focus);
    return () => window.removeEventListener("hashchange", focus);
  }, []);
  const pathField = useField(form.fields.path);
  const numberField = useField(form.fields.number);
  const body = useField(form.fields.body);
  const reply = (
    <Button
      type="submit"
      form="reply"
      variant="primary"
      className={cn("h-9 px-3.5 disabled:bg-primary/75 disabled:text-primary-foreground", mobile && "flex-1")}
      disabled={form.pending || !body.value.trim()}
    >
      Reply
    </Button>
  );
  return (
    <div className="flex flex-col gap-2.5 rounded-md border border-border bg-card p-4">
      <form {...form.props} id="reply" className="flex scroll-mt-24 flex-col gap-2.5">
        {form.hidden}
        <input {...pathField.input({ type: "hidden" })} />
        <input {...numberField.input({ type: "hidden" })} />
        <Textarea
          {...body.textarea()}
          ref={textarea}
          placeholder="Add details that move this forward…"
          aria-label="Reply"
          rows={3}
          disabled={form.pending}
          className="h-[88px] min-h-[88px] p-3 text-body"
        />
        <FormErrors form={form} />
      </form>
      <div className="flex flex-col gap-2.5 sm:flex-row sm:items-center sm:justify-between">
        <p className="text-caption text-muted-foreground">Just want to show support? Use ▲ upvote instead of replying.</p>
        <div className="flex items-center gap-2 max-sm:w-full max-sm:[&>*]:flex-1">
          {canChangeState && <IssueStateButton key={closed ? "closed" : "open"} formKey={`reply#${path}#${number}`} path={path} number={number} closed={closed} />}
          {reply}
        </div>
      </div>
    </div>
  );
}

type Answers = Record<string, string | boolean>;

export function CreateIssueDialog({ path, templates, initial, back }: { path: string; templates: IssueTemplate[]; initial?: string; back: string }) {
  const selected = templates.find((template) => template.key === initial);
  const [step, setStep] = useState(selected ? 2 : 1);
  const [open, setOpen] = useState(true);
  const form = useForm(createIssue, { initial: { path, template: (selected ?? templates[0]).key, title: "", body: "", answers: "{}" } });
  const pathField = useField(form.fields.path);
  const type = useField(form.fields.template);
  const title = useField(form.fields.title);
  const body = useField(form.fields.body);
  const answers = useField(form.fields.answers);
  const template = templates.find((item) => item.key === type.value) ?? templates[0];
  const values: Answers = JSON.parse(answers.value);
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
          <input {...answers.input({ type: "hidden" })} />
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
              if (value !== type.value) {
                type.set(value);
                answers.set("{}");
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
              {template.fields.map((field) => (
                <CustomField key={field.order} field={field} value={values[field.order]}
                  onChange={(value) => answers.set(JSON.stringify({ ...values, [field.order]: value }))} />
              ))}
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
