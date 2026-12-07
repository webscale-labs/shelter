"use client";

import * as React from "react";
import Cancel01Icon from "@hugeicons/core-free-icons/Cancel01Icon";
import CheckmarkBadge01Icon from "@hugeicons/core-free-icons/CheckmarkBadge01Icon";
import Copy01Icon from "@hugeicons/core-free-icons/Copy01Icon";
import MoreHorizontalIcon from "@hugeicons/core-free-icons/MoreHorizontalIcon";
import Search01Icon from "@hugeicons/core-free-icons/Search01Icon";
import Tick02Icon from "@hugeicons/core-free-icons/Tick02Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { FormErrors, useField, useForm } from "@treatjs/react";
import { changeIssueState, deleteIssue, updateIssueDetail } from "$/issues";
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from "@/components/ui/alert-dialog";
import { Badge } from "@/components/ui/badge";
import { Avatar, AvatarFallback, AvatarImage } from "@/components/ui/avatar";
import { Button } from "@/components/ui/button";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuLinkItem, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { Kbd, KbdGroup } from "@/components/ui/kbd";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { copyWithToast } from "@/components/shell/clone";
import { projectHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

export type IssueDetailPickerItem = {
  value: string;
  label: string;
  detail?: string;
  avatarUrl?: string | null;
  color?: string;
  state?: string;
  selected: boolean;
};

type PickerKind = "assignee" | "label" | "proposal";

const pickerTitles: Record<PickerKind, string> = {
  assignee: "Assign people",
  label: "Apply labels",
  proposal: "Link a proposal",
};

const pickerPlaceholders: Record<PickerKind, string> = {
  assignee: "Search contributors",
  label: "Filter labels",
  proposal: "Search proposals",
};

const pickerFooters: Record<PickerKind, string> = {
  assignee: "Only invited contributors can be assigned.",
  label: "Changes apply as soon as you toggle a label.",
  proposal: "Only proposals that are open or already linked are listed.",
};

const proposalStateLabels: Record<string, { label: string; tone: "neutral" | "accent" | "success" | "warning" }> = {
  draft: { label: "Draft", tone: "warning" },
  open: { label: "Open", tone: "accent" },
  merged: { label: "Merged", tone: "success" },
  closed: { label: "Closed", tone: "neutral" },
};

/**
 * The sidebar picker of the issue page: assignees, labels, or linked proposals. Each row is its
 * own `updateIssueDetail` form, so a click applies that one change and the popover stays open for
 * the next one. The parent supplies the trigger as `children`.
 */
export function IssueDetailPicker({
  path,
  number,
  kind,
  items,
  viewer,
  mobile = false,
  children,
}: {
  path: string;
  number: number;
  kind: PickerKind;
  items: IssueDetailPickerItem[];
  viewer?: string;
  mobile?: boolean;
  children?: React.ReactNode;
}) {
  const [open, setOpen] = React.useState(false);
  const [query, setQuery] = React.useState("");
  const normalizedQuery = query.trim().toLowerCase();
  const listed = normalizedQuery
    ? items.filter((item) => item.label.toLowerCase().includes(normalizedQuery) || item.value.toLowerCase().includes(normalizedQuery))
    : items;
  const viewerItem = kind === "assignee" && viewer ? items.find((item) => item.value === viewer) : undefined;
  const others = viewerItem ? listed.filter((item) => item.value !== viewer) : listed;
  const triggerLabel = kind === "proposal" ? "+ Link" : "Edit";

  return (
    <Popover open={open} onOpenChange={(next) => { setOpen(next); if (!next) setQuery(""); }}>
      <PopoverTrigger
        render={
          <Button
            type="button"
            variant="ghost"
            size="sm"
            className={cn(
              "h-auto shrink-0 rounded-sm px-0 py-0 text-caption font-normal text-muted-foreground hover:bg-transparent hover:text-foreground",
              mobile && "px-0",
            )}
          />
        }
      >
        {children ?? triggerLabel}
      </PopoverTrigger>
      <PopoverContent align="end" sideOffset={6} className="w-80 gap-0 overflow-hidden p-0">
        <div className="flex items-center gap-2 border-b px-3 py-2.5">
          <h2 className="min-w-0 flex-1 text-label font-semibold">{pickerTitles[kind]}</h2>
          <Button type="button" variant="ghost" size="icon-sm" aria-label={`Close ${pickerTitles[kind].toLowerCase()}`} onClick={() => setOpen(false)}>
            <HugeiconsIcon icon={Cancel01Icon} strokeWidth={2} />
          </Button>
        </div>
        <div className="px-3 pb-1.5 pt-2.5">
          <div className="relative">
            <HugeiconsIcon aria-hidden icon={Search01Icon} strokeWidth={2} className="pointer-events-none absolute inset-y-0 start-2.5 my-auto size-4 text-muted-foreground" />
            <Input
              type="search"
              value={query}
              onChange={(event) => setQuery(event.target.value)}
              placeholder={pickerPlaceholders[kind]}
              aria-label={pickerPlaceholders[kind]}
              maxLength={64}
              autoFocus
              className="ps-8"
            />
          </div>
        </div>
        {viewerItem && (
          <div className="border-b px-3 pb-[9px] pt-[7px]">
            <PickerRow
              path={path}
              number={number}
              kind={kind}
              item={{ ...viewerItem, label: "Assign yourself", detail: undefined }}
              formKey={`${path}#${number}#${kind}#${viewerItem.value}`}
              emphasize
            />
          </div>
        )}
        <div className="max-h-80 overflow-y-auto overscroll-contain py-1">
          {others.length > 0 ? (
            others.map((item) => (
              <PickerRow key={`${kind}:${item.value}`} path={path} number={number} kind={kind} item={item} formKey={`${path}#${number}#${kind}#${item.value}`} />
            ))
          ) : (
            <p className="px-3 py-6 text-center text-caption text-muted-foreground">
              {normalizedQuery ? "No matches." : kind === "assignee" ? "No contributors to assign." : kind === "label" ? "No labels yet." : "No proposals to link."}
            </p>
          )}
        </div>
        <p className="border-t bg-muted px-3 py-2.5 text-caption text-muted-foreground">{pickerFooters[kind]}</p>
      </PopoverContent>
    </Popover>
  );
}

function PickerRow({
  path,
  number,
  kind,
  item,
  formKey,
  emphasize = false,
}: {
  path: string;
  number: number;
  kind: PickerKind;
  item: IssueDetailPickerItem;
  formKey: string;
  emphasize?: boolean;
}) {
  const form = useForm(updateIssueDetail, {
    key: `${formKey}#${item.selected ? "on" : "off"}`,
    initial: { path, number, kind, target: item.value, enabled: !item.selected },
  });
  const pathField = useField(form.fields.path);
  const numberField = useField(form.fields.number);
  const kindField = useField(form.fields.kind);
  const target = useField(form.fields.target);
  const enabled = useField(form.fields.enabled);
  const stateBadge = item.state ? proposalStateLabels[item.state] : undefined;
  return (
    <form {...form.props} className="w-full">
      {form.hidden}
      <input {...pathField.input({ type: "hidden" })} />
      <input {...numberField.input({ type: "hidden" })} />
      <input {...kindField.input({ type: "hidden" })} />
      <input {...target.input({ type: "hidden" })} />
      <input {...enabled.checkbox()} hidden />
      <button
        type="submit"
        aria-pressed={item.selected}
        disabled={form.pending}
        className={cn(
          "flex w-full items-start gap-2 rounded-sm px-3 py-[7px] text-start text-label hover:bg-secondary focus-ring outline-transparent focus-visible:outline-ring",
          "disabled:cursor-progress",
        )}
      >
        <PickerCheck checked={item.selected} glyph={kind !== "label"} className="mt-0.5" />
        {kind === "assignee" ? (
          <>
            <Avatar size="sm">
              {item.avatarUrl && <AvatarImage src={item.avatarUrl} alt="" />}
              <AvatarFallback>{item.label.slice(0, 1)}</AvatarFallback>
            </Avatar>
            <span className={cn("min-w-0 flex-1 truncate", emphasize ? "font-bold" : "font-normal")}>{item.label}</span>
            {item.detail && <span className="shrink-0 text-caption text-muted-foreground">{item.detail}</span>}
          </>
        ) : kind === "label" ? (
          <>
            <span className="flex h-5 shrink-0 items-center gap-1.5 rounded-full bg-secondary px-1.5 text-caption text-secondary-foreground">
              {item.color && <span aria-hidden className="size-1.5 rounded-full" style={{ backgroundColor: item.color }} />}
              {item.label}
            </span>
            <span className="min-w-0 flex-1" />
            {item.detail && <span className="shrink-0 text-caption text-muted-foreground">{item.detail}</span>}
          </>
        ) : (
          <span className="flex min-w-0 flex-1 flex-col gap-1">
            <span className="truncate text-caption font-semibold">{item.label}</span>
            <span className="flex min-w-0 flex-wrap items-center gap-1.5">
              {stateBadge && <Badge size="sm" tone={stateBadge.tone} className="shrink-0 font-normal">{stateBadge.label}</Badge>}
              {item.detail && <span className="truncate text-caption text-muted-foreground">{item.detail}</span>}
            </span>
          </span>
        )}
      </button>
    </form>
  );
}

function PickerCheck({ checked, glyph = false, className }: { checked: boolean; glyph?: boolean; className?: string }) {
  if (glyph) {
    return (
      <span aria-hidden className={cn("grid size-3.5 shrink-0 place-items-center text-caption font-bold text-success", className)}>
        {checked ? "✓" : null}
      </span>
    );
  }
  return (
    <span
      aria-hidden
      className={cn(
        "grid size-3.5 shrink-0 place-items-center rounded-sm border",
        checked ? "border-primary bg-primary text-primary-foreground" : "border-border bg-card",
        className,
      )}
    >
      {checked && <HugeiconsIcon icon={Tick02Icon} strokeWidth={3} className="size-2.5" />}
    </span>
  );
}

/** Issue actions shown on both desktop and mobile. */
export function IssueDetailActions({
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
  const uid = React.useId();
  const [confirmDelete, setConfirmDelete] = React.useState(false);
  const form = useForm(changeIssueState, {
    key: `issue-actions#${path}#${number}#${uid}#${closed ? "closed" : "open"}`,
    initial: { path, number, closed: !closed },
  });
  const pathField = useField(form.fields.path);
  const numberField = useField(form.fields.number);
  const closedField = useField(form.fields.closed);
  const deletion = useForm(deleteIssue, {
    key: `issue-delete#${path}#${number}#${uid}`,
    initial: { path, number },
  });
  const deletePath = useField(deletion.fields.path);
  const deleteNumber = useField(deletion.fields.number);
  return (
    <>
      <form {...form.props} hidden>
        {form.hidden}
        <input {...pathField.input({ type: "hidden" })} />
        <input {...numberField.input({ type: "hidden" })} />
        <input {...closedField.checkbox()} hidden />
      </form>
      <DropdownMenu>
        <DropdownMenuTrigger render={<Button type="button" variant="secondary" size={mobile ? "icon-lg" : "icon"} aria-label="Issue actions" className={mobile ? undefined : "h-9 w-auto px-3.5"} />}>
          <HugeiconsIcon icon={MoreHorizontalIcon} strokeWidth={2} />
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end" className="w-56">
          <DropdownMenuItem onClick={() => copyWithToast(issueUrl(path, number), "Copied the issue link")}>
            <HugeiconsIcon icon={Copy01Icon} strokeWidth={2} />
            Copy issue link
          </DropdownMenuItem>
          {canChangeState && (
            <>
              <DropdownMenuSeparator />
              <DropdownMenuLinkItem href={projectHref(path, "/issues/[number]/edit", { number })}>Edit issue</DropdownMenuLinkItem>
              <DropdownMenuItem disabled={form.pending} onClick={() => { void form.submit(); }}>
                <HugeiconsIcon icon={CheckmarkBadge01Icon} strokeWidth={2} />
                {closed ? "Reopen issue" : "Close issue"}
              </DropdownMenuItem>
              <DropdownMenuItem className="text-destructive" onClick={() => setConfirmDelete(true)}>Delete issue…</DropdownMenuItem>
            </>
          )}
        </DropdownMenuContent>
      </DropdownMenu>
      {canChangeState && (
        <AlertDialog open={confirmDelete} onOpenChange={(open) => { if (!deletion.pending) setConfirmDelete(open); }}>
          <AlertDialogContent>
            <form {...deletion.props} className="flex flex-col gap-3.5">
              {deletion.hidden}
              <input {...deletePath.input({ type: "hidden" })} />
              <input {...deleteNumber.input({ type: "hidden" })} />
              <AlertDialogHeader>
                <AlertDialogTitle>Delete issue #{number}?</AlertDialogTitle>
                <AlertDialogDescription>This permanently removes the issue and its discussion. This cannot be undone.</AlertDialogDescription>
              </AlertDialogHeader>
              <FormErrors form={deletion} />
              <AlertDialogFooter>
                <AlertDialogCancel disabled={deletion.pending}>Cancel</AlertDialogCancel>
                <AlertDialogAction type="submit" disabled={deletion.pending}>Delete issue</AlertDialogAction>
              </AlertDialogFooter>
            </form>
          </AlertDialogContent>
        </AlertDialog>
      )}
    </>
  );
}

/**
 * The ••• menu of one reply: copy a link to it, and mark or unmark it as the answer. The parent
 * shows it on the rows it chooses.
 */
export function IssueCommentActions({
  path,
  number,
  commentId,
  answerId,
  canMarkAnswer,
  mobile = false,
}: {
  path: string;
  number: number;
  commentId: string;
  answerId: string | null;
  canMarkAnswer: boolean;
  mobile?: boolean;
}) {
  const isAnswer = answerId === commentId;
  const uid = React.useId();
  const form = useForm(updateIssueDetail, {
    key: `${path}#${number}#answer#${commentId}#${uid}#${isAnswer ? "marked" : "plain"}`,
    initial: { path, number, kind: "answer", target: commentId, enabled: !isAnswer },
  });
  const pathField = useField(form.fields.path);
  const numberField = useField(form.fields.number);
  const kindField = useField(form.fields.kind);
  const target = useField(form.fields.target);
  const enabled = useField(form.fields.enabled);
  return (
    <>
      <form {...form.props} hidden>
        {form.hidden}
        <input {...pathField.input({ type: "hidden" })} />
        <input {...numberField.input({ type: "hidden" })} />
        <input {...kindField.input({ type: "hidden" })} />
        <input {...target.input({ type: "hidden" })} />
        <input {...enabled.checkbox()} hidden />
      </form>
      <DropdownMenu>
        <DropdownMenuTrigger
          render={<Button type="button" variant="ghost" size={mobile ? "icon" : "icon-sm"} aria-label="Reply actions" className="text-muted-foreground" />}
        >
          <HugeiconsIcon icon={MoreHorizontalIcon} strokeWidth={2} />
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end" className="w-56">
          <DropdownMenuItem onClick={() => copyWithToast(`${issueUrl(path, number)}#reply-${commentId}`, "Copied the reply link")}>
            <HugeiconsIcon icon={Copy01Icon} strokeWidth={2} />
            Copy reply link
          </DropdownMenuItem>
          {canMarkAnswer && (
            <>
              <DropdownMenuSeparator />
              <DropdownMenuItem disabled={form.pending} onClick={() => { void form.submit(); }}>
                <HugeiconsIcon icon={CheckmarkBadge01Icon} strokeWidth={2} />
                {isAnswer ? "Unmark as answer" : "Mark as answer"}
              </DropdownMenuItem>
            </>
          )}
        </DropdownMenuContent>
      </DropdownMenu>
    </>
  );
}

/** The issue's own URL; the origin is read at click time, since the server renders none. */
function issueUrl(path: string, number: number) {
  const href = projectHref(path, "/issues/[number]", { number });
  return `${location.origin}${href}`;
}

const SEARCH_PLACEHOLDER = "Search issues and filter by label:, author:, or votes:>10…";

/**
 * The full-width issue search of the detail page, from `md` up. ⌘K/Ctrl+K focuses it while it is
 * shown, so the hint in its corner is true on this page.
 */
export function IssueDetailSearch({ base, className }: { base: string; className?: string }) {
  const inputRef = React.useRef<HTMLInputElement>(null);
  const [apple, setApple] = React.useState(false);

  React.useEffect(() => {
    setApple(/Mac|iPhone|iPad/.test(navigator.platform));
  }, []);

  React.useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (!(event.metaKey || event.ctrlKey) || event.altKey || event.key.toLowerCase() !== "k") return;
      if (!window.matchMedia("(min-width: 768px)").matches) return;
      const input = inputRef.current;
      if (!input || input.offsetParent === null) return;
      event.preventDefault();
      event.stopPropagation();
      input.focus();
      input.select();
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, []);

  return (
    <form
      action={base}
      method="get"
      role="search"
      className={cn("hidden min-h-[64px] w-full items-center gap-3 rounded-[10px] border bg-background px-4 py-4 md:flex", className)}
    >
      <HugeiconsIcon aria-hidden icon={Search01Icon} strokeWidth={2} className="size-5 shrink-0 text-muted-foreground" />
      <Input
        ref={inputRef}
        type="search"
        name="q"
        aria-label="Search issues"
        aria-keyshortcuts="Meta+K Control+K"
        maxLength={128}
        placeholder={SEARCH_PLACEHOLDER}
        className="h-auto min-w-0 flex-1 border-transparent bg-transparent px-0 py-0 text-body placeholder:text-muted-foreground focus-visible:outline-transparent"
      />
      <KbdGroup aria-hidden>
        <Kbd>{apple ? "⌘" : "Ctrl"}</Kbd>
        <Kbd>K</Kbd>
      </KbdGroup>
      <noscript><Button type="submit" size="sm" variant="secondary">Search</Button></noscript>
    </form>
  );
}
