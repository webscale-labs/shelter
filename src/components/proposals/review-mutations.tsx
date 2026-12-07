"use client";

import * as React from "react";
import Tick02Icon from "@hugeicons/core-free-icons/Tick02Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { navigate, refresh } from "@treatjs/client";
import { toast } from "sonner";

import { LiningFigures } from "@/components/lining-figures";
import { Avatar, AvatarFallback } from "@/components/ui/avatar";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { DiffView, type DiffAnnotation, type DiffFileData, type DiffLayout, type DiffSelection, type DiffSide } from "@/components/ui/diff-view";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { projectHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";
import { createProposalThread, replyProposalThread, resolveProposalThread, type DiffThread } from "$/proposals/threads";
import { setProposalChangeReviewed, setProposalFileViewed } from "$/proposals/rpc";

import { canAnchorInline, diffAnchor, outdatedLabel, shortId, timeAgo } from "./review-data";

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
export type FileOwner = { changeId: string; commitId: string };

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/** Avatar of a username, without any profile lookup the page does not have. */
function AuthorAvatar({ name }: { name: string }) {
  return (
    <Avatar size="sm" className="size-5">
      <AvatarFallback className="text-[10px]">{name.slice(0, 1)}</AvatarFallback>
    </Avatar>
  );
}

/**
 * One inline diff thread: its comments, a reply box, and resolve/unresolve. A thread that no
 * longer has a line says why, and links to the change that holds it.
 */
function ThreadCard({
  path,
  number,
  thread,
  readOnly,
  className,
}: {
  path: string;
  number: number;
  thread: DiffThread;
  /** A merged or closed view shows the thread without letting it be answered. */
  readOnly: boolean;
  className?: string;
}) {
  const [body, setBody] = React.useState("");
  const [busy, setBusy] = React.useState<"reply" | "resolve" | null>(null);
  const outdated = outdatedLabel(thread.outdated, thread.addressed_in);
  const anchorHref = `${projectHref(path, "/proposals/[number]/changes", { number })}?change=${encodeURIComponent(thread.change_id)}`;
  const comments = thread.comments;

  const send = () => {
    const text = body.trim();
    if (!text || busy) return;
    setBusy("reply");
    replyProposalThread(path, number, thread.id, text, false)
      .then(() => {
        setBody("");
        void refresh();
      })
      .catch((error: unknown) => toast.error(message(error)))
      .finally(() => setBusy(null));
  };

  const toggleResolved = () => {
    if (busy) return;
    setBusy("resolve");
    resolveProposalThread(path, number, thread.id, !thread.resolved)
      .then(() => void refresh())
      .catch((error: unknown) => toast.error(message(error)))
      .finally(() => setBusy(null));
  };

  return (
    <Card size="sm" className={cn("gap-2 bg-card px-3 py-2.5", className)}>
      <div className="flex flex-wrap items-center gap-2">
        <AuthorAvatar name={thread.starter} />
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
        <span className="ms-auto text-caption text-muted-foreground">{timeAgo(thread.created_at)}</span>
        {!readOnly && (
          <Button size="sm" variant="ghost" status={busy === "resolve" ? "loading" : "idle"} onClick={toggleResolved}>
            {thread.resolved ? "Unresolve" : "Resolve"}
          </Button>
        )}
      </div>

      <div className="flex flex-col gap-2">
        {comments.map((comment, index) => (
          <div key={comment.id} className="flex flex-col gap-0.5">
            {index > 0 && (
              <span className="text-caption text-muted-foreground">
                {comment.author} · {timeAgo(comment.created_at)}
              </span>
            )}
            <p className="whitespace-pre-wrap text-label text-foreground">{comment.body}</p>
          </div>
        ))}
      </div>

      {outdated && (
        <a href={anchorHref} className="w-fit text-caption text-accent">
          Ported from rev {thread.original_revision} · open in Changes
        </a>
      )}

      {!readOnly && (
        <div className="flex flex-col gap-1.5">
          <Textarea
            value={body}
            onChange={(event) => setBody(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
                event.preventDefault();
                send();
              }
            }}
            rows={2}
            placeholder="Reply…"
            aria-label={`Reply to ${thread.starter}`}
            className="min-h-16 text-label"
          />
          <div className="flex items-center justify-end">
            <Button size="sm" variant="secondary" status={busy === "reply" ? "loading" : "idle"} disabled={!body.trim()} onClick={send}>
              Reply
            </Button>
          </div>
        </div>
      )}
    </Card>
  );
}

/** The composer a selection opens: a new thread at the selected line of the shown diff. */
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
  const [busy, setBusy] = React.useState(false);

  const send = () => {
    const text = body.trim();
    if (!text || busy) return;
    setBusy(true);
    createProposalThread(
      path,
      number,
      owner.changeId,
      owner.commitId,
      filePath,
      side === "additions" ? "new" : "old",
      line,
      text,
      hold,
    )
      .then(() => {
        onDone();
        void refresh();
      })
      .catch((error: unknown) => toast.error(message(error)))
      .finally(() => setBusy(false));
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
        <Button size="sm" variant="primary" status={busy ? "loading" : "idle"} disabled={!body.trim()} onClick={send}>
          Comment
        </Button>
      </div>
      <p className="text-caption text-muted-foreground">
        Comments are attached to the change that last touched the line, so they follow it through rewrites.
      </p>
    </Card>
  );
}

/** A file's changed lines with its threads; selections open a new thread. */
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
  className,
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
  commentable?: boolean;
  className?: string;
}) {
  const anchor = React.useMemo(() => diffAnchor(toCommit, commitDiff), [commitDiff, toCommit]);
  const [selection, setSelection] = React.useState<DiffSelection | null>(null);
  const [viewedList, setViewedList] = React.useState<readonly string[]>(viewed ?? []);
  const viewedKey = (viewed ?? []).join("\n");
  React.useEffect(() => setViewedList(viewed ?? []), [viewedKey, viewed]);

  const baseAnnotations = React.useMemo<DiffAnnotation<ReviewAnnotation>[]>(() => {
    return threads.map((thread) => {
      const line = inlineLines ? inlineLines[thread.id]
        : canAnchorInline(thread, anchor) ? thread.position?.line : undefined;
      return {
        id: `thread:${thread.id}`,
        side: line !== undefined && thread.side === "old" ? "deletions" : "additions",
        lineNumber: line ?? 0,
        data: { kind: "thread", thread },
      };
    });
  }, [anchor, inlineLines, threads]);

  const selectedOwner = selection ? threadAnchor : undefined;
  const canCompose =
    commentable &&
    selection !== null &&
    selectedOwner !== undefined &&
    (selection.side === "additions" || commitDiff);

  const annotations = React.useMemo(() => {
    const out: Record<string, DiffAnnotation<ReviewAnnotation>[]> = Object.create(null);
    for (const annotation of baseAnnotations) {
      const filePath = annotation.data.kind === "thread" ? annotation.data.thread.file_path : null;
      if (filePath === null) continue;
      (out[filePath] ??= []).push(annotation);
    }
    if (selection && selectedOwner && canCompose) {
      (out[selection.path] ??= []).push({
        id: `composer:${selection.path}:${selection.side}:${selection.endLine}`,
        side: selection.side,
        lineNumber: Math.max(1, selection.endLine),
        data: {
          kind: "composer",
          path: selection.path,
          changeId: selectedOwner.changeId,
          commitId: selectedOwner.commitId,
          attributed: commitDiff,
          side: selection.side,
          line: selection.endLine,
        },
      });
    }
    return out;
  }, [baseAnnotations, canCompose, commitDiff, selectedOwner, selection]);

  const handleViewed = (filePath: string, next: boolean) => {
    if (!viewedEditable) return;
    const before = viewedList;
    setViewedList((current) =>
      next ? (current.includes(filePath) ? current : [...current, filePath]) : current.filter((item) => item !== filePath),
    );
    setProposalFileViewed(path, number, filePath, next)
      .then(() => void refresh())
      .catch((error: unknown) => {
        setViewedList(before);
        toast.error(message(error));
      });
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
      className={className}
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
    if (event.defaultPrevented || event.altKey || event.metaKey || event.ctrlKey ||
      (event.target instanceof Element && event.target.closest("input, textarea, select, [contenteditable]"))) return;
    const to = event.key === "j" ? newer : event.key === "k" ? older : null;
    if (to) {
      event.preventDefault();
      void navigate(to);
    }
  }}>{children}</div>;
}

/** Marks the selected change reviewed, or clears its mark. */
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
  const [busy, setBusy] = React.useState(false);
  const toggle = () => {
    if (busy) return;
    setBusy(true);
    setProposalChangeReviewed(path, number, changeId, !reviewed)
      .then(() => void refresh())
      .catch((error: unknown) => toast.error(message(error)))
      .finally(() => setBusy(false));
  };
  return (
    <Button
      size="sm"
      variant={reviewed ? "secondary" : "primary"}
      status={busy ? "loading" : "idle"}
      onClick={toggle}
    >
      {reviewed ? "Reviewed ✓ · clear" : "Mark change reviewed"}
    </Button>
  );
}

/** `icon` is the file's rendered `FileIcon`: the server picks it, so the icon table stays out of the browser bundle. */
type FileRow = { path: string; additions: number; deletions: number; changeId?: string; icon?: React.ReactNode };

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

function TreeBranch({
  node,
  viewed,
  unresolved,
  depth,
  onPick,
  picked,
  folderIcon,
}: {
  node: TreeNode;
  viewed: ReadonlySet<string>;
  unresolved: Readonly<Record<string, number>>;
  depth: number;
  onPick: (path: string) => void;
  picked: string | null;
  folderIcon?: React.ReactNode;
}) {
  const children = [...node.children.values()].sort((left, right) => {
    if (left.dir !== right.dir) return left.dir ? -1 : 1;
    return left.name.localeCompare(right.name);
  });
  if (!node.dir && node.file) {
    const file = node.file;
    const count = unresolved[file.path] ?? 0;
    return (
      <li>
        <button
          type="button"
          data-path={file.path}
          onClick={() => onPick(file.path)}
          className={cn(
            "flex w-full items-center gap-2 rounded-sm px-2 py-1 text-start text-caption hover:bg-secondary",
            picked === file.path && "bg-secondary",
          )}
          style={{ paddingInlineStart: `${depth * 10 + 8}px` }}
        >
          {file.icon}
          <span className={cn("min-w-0 flex-1 truncate", viewed.has(file.path) && "text-muted-foreground")} title={file.path}>
            {node.name}
          </span>
          {/* Every file here is modified; only a viewed mark tells them apart. */}
          {viewed.has(file.path) && (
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
  return (
    <li>
      <div
        className="flex items-center gap-2 px-2 py-0.5 text-caption text-muted-foreground"
        style={{ paddingInlineStart: `${depth * 10 + 8}px` }}
      >
        {folderIcon}
        <span className="min-w-0 truncate">{node.name}/</span>
      </div>
      <ul>
        {children.map((child) => (
          <TreeBranch
            key={child.path}
            node={child}
            viewed={viewed}
            unresolved={unresolved}
            depth={depth + 1}
            onPick={onPick}
            picked={picked}
            folderIcon={folderIcon}
          />
        ))}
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

  React.useEffect(() => {
    if (focus) setPicked(focus);
  }, [focus]);

  const needle = filter.trim().toLowerCase();
  const matches = needle ? files.filter((file) => file.path.toLowerCase().includes(needle)) : [];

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
            {matches.map((file) => (
              <TreeBranch
                key={file.path}
                node={{ name: file.path.split("/").at(-1) ?? file.path, path: file.path, dir: false, children: new Map(), file }}
                viewed={viewedSet}
                unresolved={unresolved}
                depth={0}
                onPick={pick}
                picked={picked}
                folderIcon={folderIcon}
              />
            ))}
          </ul>
        ) : (
          <ul>
            {[...tree.children.values()]
              .sort((left, right) => {
                if (left.dir !== right.dir) return left.dir ? -1 : 1;
                return left.name.localeCompare(right.name);
              })
              .map((child) => (
                <TreeBranch
                  key={child.path}
                  node={child}
                  viewed={viewedSet}
                  unresolved={unresolved}
                  depth={0}
                  onPick={pick}
                  picked={picked}
                  folderIcon={folderIcon}
                />
              ))}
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

/** Selects the two revisions an interdiff compares, and whether rebase-only changes are hidden. */
export function InterdiffControls({
  path,
  number,
  revisions,
  from,
  to,
  hideRebaseOnly,
}: {
  path: string;
  number: number;
  revisions: { version: number }[];
  from: number;
  to: number;
  hideRebaseOnly: boolean;
}) {
  const go = (nextFrom: number, nextTo: number, hide: boolean) => {
    const search = new URLSearchParams();
    search.set("from", String(nextFrom));
    search.set("to", String(nextTo));
    if (!hide) search.set("hide", "0");
    void navigate(`${projectHref(path, "/proposals/[number]/evolution", { number })}?${search.toString()}`);
  };
  const versions = revisions.map((revision) => revision.version);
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

/** Threads a rewrite made outdated, shown beside the interdiff change they belong to. */
export function AddressedThreads({
  path,
  number,
  threads,
  readOnly = true,
  className,
}: {
  path: string;
  number: number;
  threads: DiffThread[];
  /** Historic interdiffs show the thread without letting it be answered. */
  readOnly?: boolean;
  className?: string;
}) {
  if (threads.length === 0) return null;
  return (
    <div className={cn("flex flex-col gap-2 px-3 py-2.5", className)}>
      {threads.map((thread) => (
        <ThreadCard key={thread.id} path={path} number={number} thread={thread} readOnly={readOnly} />
      ))}
    </div>
  );
}

