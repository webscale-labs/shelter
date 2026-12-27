"use client";

import * as React from "react";
import Tick02Icon from "@hugeicons/core-free-icons/Tick02Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { navigate, refresh } from "@treatjs/client";
import { FormErrors, useField, useForm } from "@treatjs/react";
import { toast } from "sonner";

import { WithAccount, hasAccount, useVisiting } from "@/components/shell/visiting";
import { FieldIssues } from "@/components/field-issues";
import { LiningFigures } from "@/components/lining-figures";
import { errorMessage } from "@/components/problem";
import { Time } from "@/components/time";
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from "@/components/ui/alert-dialog";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { DiffView, type DiffAnnotation, type DiffFileData, type DiffLayout, type DiffSelection, type DiffSide } from "@/components/ui/diff-view";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { shortId } from "@/lib/format";
import { proposalHref, withSearch } from "@/lib/project-route";
import { cn, isEditableTarget } from "@/lib/utils";
import type { DiffThread } from "$/proposals/threads";
import {
  createProposalThread,
  deleteProposalThreadComment,
  replyProposalThread,
  resolveProposalThread,
  setProposalChangeReviewed,
  setProposalFileViewed,
} from "$/proposals/rpc";

import { PersonAvatar } from "./person-avatar";
import { canAnchorInline, diffAnchor, outdatedLabel } from "./review-data";
import { useAction } from "./use-action";

/** One thing hosted between diff lines: a thread, or the composer for the selected lines. */
type ReviewAnnotation =
  | { kind: "thread"; thread: DiffThread }
  | {
    kind: "composer";
    path: string;
    changeId: string;
    commitId: string;
    /** Whether the change is the file's known owner, not just the shown range's head. */
    attributed: boolean;
    side: DiffSide;
    line: number;
  };

/** Where a file's lines may be commented on: its last change in the shown range. */
type FileOwner = { changeId: string; commitId: string };

/**
 * One inline diff thread: its comments, a reply box, and resolve/unresolve. A thread that no
 * longer has a line says why, and links to the change that holds it.
 */
function ThreadCard({
  path,
  number,
  thread,
  readOnly,
}: {
  path: string;
  number: number;
  thread: DiffThread;
  /** A merged or closed view shows the thread without letting it be answered. */
  readOnly: boolean;
}) {
  const resolve = useAction({ toastErrors: true });
  const remove = useAction({ toastErrors: true });
  const [deleting, setDeleting] = React.useState<string | null>(null);
  const outdated = outdatedLabel(thread.outdated, thread.addressed_in);
  const anchorHref = withSearch(
    proposalHref(path, number, "changes"),
    new URLSearchParams({ change: thread.change_id }),
  );

  return (
    <Card size="sm" className="gap-2 bg-card px-3 py-2.5">
      <div className="flex flex-wrap items-center gap-2">
        <PersonAvatar name={thread.starter} />
        <span className="text-label font-bold">{thread.starter}</span>
        {thread.comments.some((comment) => comment.pending) && (
          <Badge tone="outline" size="sm">
            In review
          </Badge>
        )}
        <Badge tone={outdated ? "warning" : "neutral"} size="sm">
          {outdated ?? (
            <>
              on <span className="font-mono">{shortId(thread.change_id)}</span> · line{" "}
              {thread.position?.line ?? thread.line}
            </>
          )}
        </Badge>
        {thread.resolved && (
          <Badge tone="success" size="sm">
            Resolved{thread.resolved_by ? ` by ${thread.resolved_by}` : ""}
          </Badge>
        )}
        <Time value={thread.created_at} className="ms-auto text-caption text-muted-foreground" />
        {!readOnly && (
          <WithAccount>
            <Button size="sm" variant="ghost" status={resolve.pending ? "loading" : "idle"}
              onClick={() => void resolve.run(() => resolveProposalThread(path, number, thread.id, !thread.resolved))}>
              {thread.resolved ? "Unresolve" : "Resolve"}
            </Button>
          </WithAccount>
        )}
      </div>

      <div className="flex flex-col gap-2">
        {thread.comments.map((comment, index) => (
          <div key={comment.id} className="flex flex-col gap-0.5">
            {index > 0 && (
              <span className="text-caption text-muted-foreground">
                {comment.author} · <Time value={comment.created_at} />
              </span>
            )}
            <div className="flex items-start gap-2">
              <p className="min-w-0 flex-1 whitespace-pre-wrap wrap-anywhere text-label text-foreground">{comment.body}</p>
              {comment.can_delete && (
                <Button size="sm" variant="ghost" className="h-6 shrink-0" aria-label={`Delete the comment by ${comment.author}`} onClick={() => setDeleting(comment.id)}>Delete</Button>
              )}
            </div>
          </div>
        ))}
      </div>

      {outdated && (
        <a href={anchorHref} className="w-fit text-caption text-accent">
          Ported from rev {thread.original_revision} · open in Changes
        </a>
      )}

      {!readOnly && (
        <WithAccount>
          <ThreadReply path={path} number={number} thread={thread} />
        </WithAccount>
      )}
      <AlertDialog open={deleting !== null} onOpenChange={(open) => { if (!open && !remove.pending) setDeleting(null); }}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>Delete this comment?</AlertDialogTitle>
            <AlertDialogDescription>This cannot be undone.</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel disabled={remove.pending}>Cancel</AlertDialogCancel>
            <AlertDialogAction disabled={remove.pending} onClick={() => {
              if (deleting) void remove.run(() => deleteProposalThreadComment(path, number, thread.id, deleting), () => setDeleting(null));
            }}>Delete comment</AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </Card>
  );
}

function ThreadReply({ path, number, thread }: { path: string; number: number; thread: DiffThread }) {
  const form = useForm(replyProposalThread, {
    key: `reply#${thread.id}`,
    initial: { path, number, threadId: thread.id, body: "" },
  });
  const pathField = useField(form.fields.path);
  const numberField = useField(form.fields.number);
  const threadId = useField(form.fields.threadId);
  const body = useField(form.fields.body);
  return (
    <form {...form.props} className="flex flex-col gap-1.5">
      {form.hidden}
      <input {...pathField.input({ type: "hidden" })} />
      <input {...numberField.input({ type: "hidden" })} />
      <input {...threadId.input({ type: "hidden" })} />
      <Textarea
        {...body.textarea({ rows: 2 })}
        onKeyDown={(event) => {
          if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
            event.preventDefault();
            event.currentTarget.form?.requestSubmit();
          }
        }}
        placeholder="Reply…"
        aria-label={`Reply to ${thread.starter}`}
        className="min-h-16 text-label"
      />
      <FieldIssues field={body} />
      <FormErrors form={form} />
      <div className="flex items-center justify-end">
        <Button type="submit" size="sm" variant="secondary" status={form.pending ? "loading" : "idle"} disabled={!body.value.trim()}>
          Reply
        </Button>
      </div>
    </form>
  );
}

function ThreadComposer({
  path,
  number,
  owner,
  attributed,
  side,
  line,
  filePath,
  onDone,
  onCancel,
}: {
  path: string;
  number: number;
  owner: FileOwner;
  /** Whether the owner is the file's known change; a combined diff's head only anchors the line. */
  attributed: boolean;
  side: DiffSide;
  line: number;
  filePath: string;
  onDone: () => void;
  onCancel: () => void;
}) {
  const [body, setBody] = React.useState("");
  const [hold, setHold] = React.useState(false);
  const action = useAction({ toastErrors: true });

  const send = () => {
    const text = body.trim();
    if (!text) return;
    void action.run(
      () => createProposalThread(path, number, {
        change_id: owner.changeId,
        commit_id: owner.commitId,
        file_path: filePath,
        side: side === "additions" ? "new" : "old",
        line,
        body: text,
        pending: hold,
      }),
      onDone,
    );
  };

  return (
    <Card size="sm" className="mx-2 my-1.5 gap-2 border-accent/40 bg-card px-3 py-2.5">
      <div className="flex flex-wrap items-center gap-2">
        <span className="text-caption text-muted-foreground">
          {attributed ? (
            <>
              Comment on <span className="font-mono text-foreground">{shortId(owner.changeId)}</span> · line {line}
            </>
          ) : (
            <>Comment on line {line} · attached to the change that last touched it</>
          )}
        </span>
        <label className="ms-auto flex cursor-pointer items-center gap-1.5 text-caption text-muted-foreground">
          <Checkbox checked={hold} onCheckedChange={(checked) => setHold(checked === true)} />
          Hold for review
        </label>
      </div>
      <Textarea
        autoFocus
        value={body}
        onChange={(event) => setBody(event.target.value)}
        onKeyDown={(event) => {
          if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
            event.preventDefault();
            send();
          }
          if (event.key === "Escape") onCancel();
        }}
        rows={3}
        placeholder="Leave a comment on these lines…"
        aria-label="New diff comment"
        className="min-h-20 text-label"
      />
      <div className="flex items-center justify-end gap-2">
        <Button size="sm" variant="ghost" onClick={onCancel}>
          Cancel
        </Button>
        <Button size="sm" variant="primary" status={action.pending ? "loading" : "idle"} disabled={!body.trim()} onClick={send}>
          Comment
        </Button>
      </div>
    </Card>
  );
}

export function ReviewDiff({
  path,
  number,
  files,
  threads,
  inlineLines,
  threadAnchor,
  toCommit,
  commitDiff,
  viewed,
  viewedEditable = false,
  layout,
  commentable = true,
}: {
  path: string;
  number: number;
  files: DiffFileData[];
  /** Threads positioned at the latest revision, already filtered to this view. */
  threads: DiffThread[];
  /** Lines projected onto a combined range; missing entries render above the diff. */
  inlineLines?: Readonly<Record<string, number>>;
  /** The displayed revision: the server finds which change last touched a new-side line. */
  threadAnchor?: FileOwner;
  /** The diff's new side: the commit whose tree it shows. */
  toCommit: string | null;
  /** A commit diff's old side is the merge of the commit's parents, so old-side threads fit. */
  commitDiff: boolean;
  /** Viewed paths; omit to hide the marks. */
  viewed?: readonly string[];
  /** Whether the Viewed checkbox may write. */
  viewedEditable?: boolean;
  layout: DiffLayout;
  /** Users may comment here. A visitor never can. */
  commentable?: boolean;
}) {
  const visiting = useVisiting();
  const anchor = React.useMemo(() => diffAnchor(toCommit, commitDiff), [commitDiff, toCommit]);
  const [selection, setSelection] = React.useState<DiffSelection | null>(null);
  // The marks of this page's render, with the clicks since on top until the next render has them.
  const viewedKey = (viewed ?? []).join("\n");
  const [syncedViewed, setSyncedViewed] = React.useState(viewedKey);
  const [viewedList, setViewedList] = React.useState<readonly string[]>(viewed ?? []);
  if (syncedViewed !== viewedKey) {
    setSyncedViewed(viewedKey);
    setViewedList(viewed ?? []);
  }

  // A selection is made in the browser, which knows by then whether it has an account.
  const composerOwner = commentable && selection && (!visiting || hasAccount()) && (selection.side === "additions" || commitDiff) ? threadAnchor : undefined;

  const annotations = React.useMemo(() => {
    const out: Record<string, DiffAnnotation<ReviewAnnotation>[]> = Object.create(null);
    for (const thread of threads) {
      const line = inlineLines ? inlineLines[thread.id]
        : canAnchorInline(thread, anchor) ? thread.position?.line : undefined;
      (out[thread.file_path] ??= []).push({
        id: `thread:${thread.id}`,
        side: line !== undefined && thread.side === "old" ? "deletions" : "additions",
        lineNumber: line ?? 0,
        data: { kind: "thread", thread },
      });
    }
    if (selection && composerOwner) {
      (out[selection.path] ??= []).push({
        id: `composer:${selection.path}:${selection.side}:${selection.endLine}`,
        side: selection.side,
        lineNumber: Math.max(1, selection.endLine),
        data: {
          kind: "composer",
          path: selection.path,
          changeId: composerOwner.changeId,
          commitId: composerOwner.commitId,
          attributed: commitDiff,
          side: selection.side,
          line: selection.endLine,
        },
      });
    }
    return out;
  }, [anchor, commitDiff, composerOwner, inlineLines, selection, threads]);

  const handleViewed = (filePath: string, next: boolean) => {
    const before = viewedList;
    setViewedList((current) =>
      next ? (current.includes(filePath) ? current : [...current, filePath]) : current.filter((item) => item !== filePath),
    );
    setProposalFileViewed(path, number, filePath, next).then(
      () => refresh().catch(() => window.location.reload()),
      (error: unknown) => {
        setViewedList(before);
        toast.error(errorMessage(error));
      },
    );
  };

  return (
    <DiffView<ReviewAnnotation>
      files={files}
      layout={layout}
      annotations={annotations}
      selection={selection}
      onSelectionChange={setSelection}
      viewed={viewed === undefined ? undefined : viewedList}
      onViewedChange={viewedEditable ? handleViewed : undefined}
      renderAnnotation={(annotation) => {
        if (annotation.data.kind === "thread") {
          return (
            <ThreadCard
              path={path}
              number={number}
              thread={annotation.data.thread}
              readOnly={!commentable}
            />
          );
        }
        const data = annotation.data;
        return (
          <ThreadComposer
            path={path}
            number={number}
            filePath={data.path}
            owner={{ changeId: data.changeId, commitId: data.commitId }}
            attributed={data.attributed}
            side={data.side}
            line={data.line}
            onDone={() => setSelection(null)}
            onCancel={() => setSelection(null)}
          />
        );
      }}
    />
  );
}

/** J/K navigates the change stack without taking keypresses from an editor. */
export function ChangeKeyboard({ older, newer, children }: {
  older: string | null;
  newer: string | null;
  children: React.ReactNode;
}) {
  return <div className="flex min-w-0 flex-col items-start gap-4 lg:flex-row" onKeyDown={(event) => {
    if (event.defaultPrevented || event.altKey || event.metaKey || event.ctrlKey || isEditableTarget(event.target)) return;
    const to = event.key === "j" ? newer : event.key === "k" ? older : null;
    if (to) {
      event.preventDefault();
      void navigate(to);
    }
  }}>{children}</div>;
}

export function MarkReviewedButton({
  path,
  number,
  changeId,
  reviewed,
}: {
  path: string;
  number: number;
  changeId: string;
  reviewed: boolean;
}) {
  const action = useAction({ toastErrors: true });
  return (
    <Button
      size="sm"
      variant={reviewed ? "secondary" : "primary"}
      status={action.pending ? "loading" : "idle"}
      onClick={() => void action.run(() => setProposalChangeReviewed(path, number, changeId, !reviewed))}
    >
      {reviewed ? "Reviewed ✓ · clear" : "Mark change reviewed"}
    </Button>
  );
}

/** `icon` is the file's rendered `FileIcon`: the server picks it, so the icon table stays out of the browser bundle. */
type FileRow = { path: string; additions: number; deletions: number; icon?: React.ReactNode };

type TreeNode = {
  name: string;
  path: string;
  dir: boolean;
  children: Map<string, TreeNode>;
  file?: FileRow;
};

function fileTree(files: readonly FileRow[]): TreeNode {
  const root: TreeNode = { name: "", path: "", dir: true, children: new Map() };
  for (const file of files) {
    const segments = file.path.split("/");
    let node = root;
    for (let index = 0; index < segments.length; index += 1) {
      const name = segments[index] ?? "";
      const last = index === segments.length - 1;
      const path = segments.slice(0, index + 1).join("/");
      let child = node.children.get(name);
      if (child === undefined) {
        child = { name, path, dir: !last, children: new Map() };
        node.children.set(name, child);
      }
      node = child;
    }
    node.file = file;
  }
  return root;
}

/** Directories first, then by name. */
function sortedChildren(node: TreeNode): TreeNode[] {
  return [...node.children.values()].sort((left, right) =>
    left.dir !== right.dir ? (left.dir ? -1 : 1) : left.name.localeCompare(right.name),
  );
}

type TreeView = {
  viewed: ReadonlySet<string>;
  unresolved: Readonly<Record<string, number>>;
  onPick: (path: string) => void;
  picked: string | null;
  folderIcon?: React.ReactNode;
};

function FileButton({ file, name, depth, view }: { file: FileRow; name: string; depth: number; view: TreeView }) {
  const count = view.unresolved[file.path] ?? 0;
  const viewed = view.viewed.has(file.path);
  return (
    <li>
      <button
        type="button"
        data-path={file.path}
        onClick={() => view.onPick(file.path)}
        className={cn(
          "flex w-full items-center gap-2 rounded-sm px-2 py-1 text-start text-caption hover:bg-secondary",
          view.picked === file.path && "bg-secondary",
        )}
        style={{ paddingInlineStart: `${depth * 10 + 8}px` }}
      >
        {file.icon}
        <span className={cn("min-w-0 flex-1 truncate", viewed && "text-muted-foreground")} title={file.path}>
          {name}
        </span>
        {/* Every file here is modified; only a viewed mark tells them apart. */}
        {viewed && (
          <HugeiconsIcon icon={Tick02Icon} strokeWidth={2} aria-label="Viewed" className="size-3.5 shrink-0 text-success" />
        )}
        {count > 0 && (
          <span className="shrink-0 text-caption text-warning-text" title={`${count} unresolved`}>
            {count}
          </span>
        )}
        <span className="shrink-0 font-mono text-caption text-syntax-string">+{file.additions}</span>
        <span className="shrink-0 font-mono text-caption text-syntax-constant">−{file.deletions}</span>
      </button>
    </li>
  );
}

function TreeBranch({ node, depth, view }: { node: TreeNode; depth: number; view: TreeView }) {
  if (!node.dir && node.file) return <FileButton file={node.file} name={node.name} depth={depth} view={view} />;
  return (
    <li>
      <div
        className="flex items-center gap-2 px-2 py-0.5 text-caption text-muted-foreground"
        style={{ paddingInlineStart: `${depth * 10 + 8}px` }}
      >
        {view.folderIcon}
        <span className="min-w-0 truncate">{node.name}/</span>
      </div>
      <ul>
        {sortedChildren(node).map((child) => <TreeBranch key={child.path} node={child} depth={depth + 1} view={view} />)}
      </ul>
    </li>
  );
}

/**
 * The Files tab's tree: filter, viewed marks and per-file counts. Picking a file scrolls its
 * diff card into view, without changing the URL. On wide screens it stays in view beside the
 * diff, and its list scrolls on its own. `folderIcon` is the server-rendered directory icon.
 */
export function FileTreePanel({
  files,
  viewed,
  unresolved,
  focus,
  title,
  summary,
  folderIcon,
}: {
  files: FileRow[];
  viewed: readonly string[];
  unresolved: Record<string, number>;
  focus: string | null;
  title: string;
  summary?: string;
  folderIcon?: React.ReactNode;
}) {
  const [filter, setFilter] = React.useState("");
  const [picked, setPicked] = React.useState<string | null>(focus);
  const [syncedFocus, setSyncedFocus] = React.useState(focus);
  if (syncedFocus !== focus) {
    setSyncedFocus(focus);
    if (focus) setPicked(focus);
  }
  const viewedSet = React.useMemo(() => new Set(viewed), [viewed]);
  const tree = React.useMemo(() => fileTree(files), [files]);

  const pick = (path: string) => {
    setPicked(path);
    const target = [...document.querySelectorAll<HTMLElement>('[data-slot="diff-file"]')].find(
      (element) => element.dataset.path === path,
    );
    target?.scrollIntoView({ behavior: "smooth", block: "start" });
    target?.querySelector<HTMLElement>('[data-slot="diff-file-toggle"]')?.focus({ preventScroll: true });
  };

  const view: TreeView = { viewed: viewedSet, unresolved, onPick: pick, picked, folderIcon };
  const needle = filter.trim().toLowerCase();

  return (
    <Card size="sm" className="w-full gap-1 p-2.5 lg:sticky lg:top-[calc(var(--diff-sticky-top,0px)+1rem)] lg:max-h-[calc(100dvh-var(--diff-sticky-top,0px)-2rem)] lg:w-[280px] lg:shrink-0">
      <div className="flex items-center gap-2 px-1.5 pb-1.5">
        <span className="text-label font-bold">{title}</span>
        {summary && <span className="ms-auto text-caption text-muted-foreground">{summary}</span>}
      </div>
      <Input
        value={filter}
        onChange={(event) => setFilter(event.target.value)}
        placeholder="Filter files…"
        aria-label="Filter files"
        className="h-7 text-caption"
      />
      <div className="max-h-[60vh] overflow-y-auto py-1 lg:max-h-none lg:min-h-0 lg:flex-1">
        {files.length === 0 ? (
          <p className="px-2 py-1 text-caption text-muted-foreground">No changed files.</p>
        ) : needle ? (
          <ul>
            {files.filter((file) => file.path.toLowerCase().includes(needle)).map((file) => (
              <FileButton key={file.path} file={file} name={file.path.split("/").at(-1) ?? file.path} depth={0} view={view} />
            ))}
          </ul>
        ) : (
          <ul>
            {sortedChildren(tree).map((child) => <TreeBranch key={child.path} node={child} depth={0} view={view} />)}
          </ul>
        )}
      </div>
    </Card>
  );
}

/**
 * A tab whose `header` stays at the top of the window on wide screens while `children` scroll
 * under it. Its measured height becomes `--diff-sticky-top`, so the diff's file headers and the
 * file tree stick just below it; on narrow screens the header scrolls away and the offset is 0.
 */
export function StickyReviewHeader({ header, children }: { header: React.ReactNode; children: React.ReactNode }) {
  const ref = React.useRef<HTMLDivElement>(null);
  const [offset, setOffset] = React.useState(0);
  React.useLayoutEffect(() => {
    const element = ref.current;
    if (element === null) return;
    const measure = () => setOffset(getComputedStyle(element).position === "sticky" ? element.offsetHeight : 0);
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    window.addEventListener("resize", measure);
    return () => {
      observer.disconnect();
      window.removeEventListener("resize", measure);
    };
  }, []);
  return (
    <div className="flex min-w-0 flex-col gap-4" style={{ "--diff-sticky-top": `${offset}px` } as React.CSSProperties}>
      <div ref={ref} className="z-20 bg-background lg:sticky lg:top-0 lg:-my-2 lg:py-2">
        {header}
      </div>
      {children}
    </div>
  );
}

export function InterdiffControls({
  path,
  number,
  versions,
  from,
  to,
  hideRebaseOnly,
}: {
  path: string;
  number: number;
  versions: number[];
  from: number;
  to: number;
  hideRebaseOnly: boolean;
}) {
  const go = (nextFrom: number, nextTo: number, hide: boolean) => {
    const search = new URLSearchParams({ from: String(nextFrom), to: String(nextTo) });
    if (!hide) search.set("hide", "0");
    void navigate(withSearch(proposalHref(path, number, "evolution"), search));
  };
  const older = versions.filter((version) => version < to);
  const newer = versions.filter((version) => version > from);
  // One revision has nothing to compare it with.
  const single = versions.length < 2;
  const items = Object.fromEntries(versions.map((version) => [String(version), <LiningFigures key={version}>{`Rev ${version}`}</LiningFigures>]));

  return (
    <div className="flex flex-wrap items-center gap-2">
      <span className="text-label">Interdiff</span>
      <Select<string> items={items} value={String(from)} disabled={single}
        onValueChange={(next) => next !== null && go(Number(next), to, hideRebaseOnly)}>
        <SelectTrigger size="sm" aria-label="From revision">
          <SelectValue />
        </SelectTrigger>
        <SelectContent>
          {(older.length ? older : [from]).map((version) => <SelectItem key={version} value={String(version)}>{items[String(version)]}</SelectItem>)}
        </SelectContent>
      </Select>
      <span aria-hidden className="text-caption text-muted-foreground">
        →
      </span>
      <Select<string> items={items} value={String(to)} disabled={single}
        onValueChange={(next) => next !== null && go(from, Number(next), hideRebaseOnly)}>
        <SelectTrigger size="sm" aria-label="To revision">
          <SelectValue />
        </SelectTrigger>
        <SelectContent>
          {(newer.length ? newer : [to]).map((version) => <SelectItem key={version} value={String(version)}>{items[String(version)]}</SelectItem>)}
        </SelectContent>
      </Select>
      <label className="ms-auto flex cursor-pointer items-center gap-1.5 text-caption text-muted-foreground has-data-disabled:cursor-default">
        <Checkbox checked={hideRebaseOnly} disabled={single} onCheckedChange={(checked) => go(from, to, checked === true)} />
        Hide rebase-only changes
      </label>
    </div>
  );
}

/** Threads a rewrite made outdated, shown read-only beside the interdiff change they belong to. */
export function AddressedThreads({ path, number, threads }: { path: string; number: number; threads: DiffThread[] }) {
  if (threads.length === 0) return null;
  return (
    <div className="flex flex-col gap-2 px-3 py-2.5">
      {threads.map((thread) => (
        <ThreadCard key={thread.id} path={path} number={number} thread={thread} readOnly />
      ))}
    </div>
  );
}
