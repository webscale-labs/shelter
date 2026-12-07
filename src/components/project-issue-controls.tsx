"use client";

import { useEffect, useId, useRef } from "react";
import { FormErrors, useField, useForm } from "@treatjs/react";
import { changeIssueState, commentOnIssue, voteOnIssue, type IssueLabel, type IssueQuery, type IssueSummary } from "$/issues";
import { ListFilters, optionalFilterItems } from "@/components/list-filters";
import { Button } from "@/components/ui/button";
import { Textarea } from "@/components/ui/textarea";
import { Upvote } from "@/components/ui/upvote";
import { cn } from "@/lib/utils";

export function IssueFilters({ base, query, labels, authors }: { base: string; query: IssueQuery; labels: IssueLabel[]; authors: string[] }) {
  const filters = [
    { name: "label", label: "Filter by labels", values: query.labels, multiple: true as const, placeholder: "Labels", empty: "No labels.",
      items: [...query.labels.filter((name) => !labels.some((label) => label.name === name)), ...labels.map(({ name }) => name)] },
    { name: "author", label: "Filter by author", value: query.author, items: optionalFilterItems("Author", query.author, authors) },
    { name: "sort", label: "Sort issues", value: query.sort, items: [
      ...(query.search ? [{ value: "relevance", label: "Sort: Relevance" }] : []),
      { value: "votes", label: "Sort: Most votes" },
      { value: "newest", label: "Sort: Newest" },
      { value: "oldest", label: "Sort: Oldest" },
      { value: "replies", label: "Sort: Most replies" },
    ] },
  ];
  return <ListFilters base={base} fields={{ state: query.state === "closed" ? "closed" : "", q: query.search }} filters={filters} />;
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
