"use client";

import { type ComponentProps, useEffect, useId, useRef } from "react";
import { navigate } from "@treatjs/client";
import { FormErrors, useField, useForm } from "@treatjs/react";
import type { AssignedIssueQuery } from "$/assigned_issues";
import { changeIssueState, commentOnIssue, voteOnIssue, type IssueLabel, type IssueQuery, type IssueSummary } from "$/issues";
import { HiddenFields } from "@/components/hidden-fields";
import { ISSUE_SORT_ITEMS } from "@/components/issue-lists";
import { ListFilters, optionalFilterItems } from "@/components/list-filters";
import { SignInCard, WithAccount, hasAccount, useSignInHref, useVisiting } from "@/components/shell/visiting";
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
      ...ISSUE_SORT_ITEMS,
      { value: "replies", label: "Sort: Most replies" },
    ] },
  ];
  return <ListFilters base={base} fields={{ state: query.state === "closed" ? "closed" : "", q: query.search }} filters={filters} />;
}

export function AssignmentFilters({ base, query, projects }: { base: string; query: AssignedIssueQuery; projects: string[] }) {
  const filters = [
    { name: "project", label: "Filter by project", value: query.project, items: optionalFilterItems("Project", query.project, projects) },
    { name: "sort", label: "Sort assigned issues", value: query.sort, items: ISSUE_SORT_ITEMS },
  ];
  return <ListFilters base={base} fields={{ state: query.state === "closed" ? "closed" : "" }} filters={filters} />;
}

/** The votes of an issue, with the viewer's own to change. For a visitor, the button leads to sign in.
 * Until the page of a user loads, it only adds their vote: a second one changes nothing. */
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
  const visiting = useVisiting();
  const signIn = useSignInHref();
  const form = useForm(voteOnIssue, {
    key: `${path}#${item.number}#${formKey ?? uid}#${item.voted ? "voted" : "plain"}`,
    initial: { path, number: item.number, voted: !item.voted },
  });
  return (
    <form {...form.props} className="shrink-0" aria-label={`Vote on issue ${item.number}`}>
      {form.hidden}
      <HiddenFields fields={[form.fields.path, form.fields.number]} checks={[form.fields.voted]} />
      <span className={cn("contents", className)}>
        <Upvote type="button" pressed={item.voted} count={item.votes - Number(item.voted)} disabled={form.pending}
          size={size}
          onPressedChange={() => { void (visiting && !hasAccount() ? navigate(signIn) : form.submit()); }} />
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
  return (
    <form {...form.props} className="shrink-0">
      {form.hidden}
      <HiddenFields fields={[form.fields.path, form.fields.number]} checks={[form.fields.closed]} />
      <Button type="submit" className="h-9 px-3.5" variant="secondary" disabled={form.pending}>{closed ? "Reopen" : "Close issue"}</Button>
      <FormErrors form={form} />
    </form>
  );
}

/** The reply composer of the detail page, or for a visitor the way to sign in. The pinned phone bar jumps to it. */
export function IssueReply(props: ComponentProps<typeof IssueCommentForm>) {
  return (
    <div id="reply" className="flex min-w-0 scroll-mt-24 flex-col">
      <WithAccount otherwise={<SignInCard>Sign in to reply or vote.</SignInCard>}>
        <IssueCommentForm {...props} />
      </WithAccount>
    </div>
  );
}

/**
 * The detail page's reply composer. A jump to `#reply` focuses the textarea; close/reopen sits outside the form and submits its own action.
 */
function IssueCommentForm({
  path,
  number,
  closed,
  canChangeState,
}: {
  path: string;
  number: number;
  closed: boolean;
  canChangeState: boolean;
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
  const body = useField(form.fields.body);
  const reply = (
    <Button
      type="submit"
      form="reply-form"
      variant="primary"
      className="h-9 px-3.5 disabled:bg-primary/75 disabled:text-primary-foreground"
      disabled={form.pending || !body.value.trim()}
    >
      Reply
    </Button>
  );
  return (
    <div className="flex flex-col gap-2.5 rounded-md border border-border bg-card p-4">
      <form {...form.props} id="reply-form" className="flex flex-col gap-2.5">
        {form.hidden}
        <HiddenFields fields={[form.fields.path, form.fields.number]} />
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
