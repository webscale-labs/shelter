import File01Icon from "@hugeicons/core-free-icons/File01Icon";
import Folder01Icon from "@hugeicons/core-free-icons/Folder01Icon";
import GitMergeIcon from "@hugeicons/core-free-icons/GitMergeIcon";
import Link01Icon from "@hugeicons/core-free-icons/Link01Icon";
import PackageIcon from "@hugeicons/core-free-icons/PackageIcon";
import { HugeiconsIcon } from "@hugeicons/react";
import {
  browseFiles,
  type CommitSummary,
  conflictFile,
  type EntryKind,
  type FileView as File,
  type PathView,
} from "$/reads";
import { FileView } from "@/components/file-view";
import { Badge } from "@/components/ui/badge";
import {
  Breadcrumb,
  BreadcrumbItem,
  BreadcrumbLink,
  BreadcrumbList,
  BreadcrumbPage,
  BreadcrumbSeparator,
} from "@/components/ui/breadcrumb";
import { Card } from "@/components/ui/card";
import { ChangeId } from "@/components/ui/change-id";
import { type ConflictFile, ConflictView } from "@/components/ui/conflict-view";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { toConflictFile } from "@/lib/conflicts";
import { commitRev, projectHref, rawHref } from "@/lib/project-route";

const ENTRY_ICONS: Record<EntryKind, typeof File01Icon> = {
  directory: Folder01Icon,
  file: File01Icon,
  symlink: Link01Icon,
  submodule: PackageIcon,
  conflict: GitMergeIcon,
};

const IMAGE = /\.(png|jpe?g|gif|webp|avif|ico|svg)$/i;

/**
 * The Files section: `/{owner}/{project}/files[/{rev}[/{file…}]]`, a directory's entries or a file of the
 * revision `rev` (the default bookmark when absent).
 */
export async function ProjectFiles({ path, segments }: { path: string; segments: string[] }) {
  const [rev, ...file] = segments;
  let view: PathView;
  // A conflict of lines (`content`, `add-add`) shows as ConflictView while its regions are
  // complete; other conflicts keep the materialized text.
  let conflict: ConflictFile | null = null;
  try {
    view = await browseFiles(path, rev ?? null, file.join("/"));
    if (view.file?.kind === "conflict" && !view.file.tooLarge && !view.file.kindConflict) {
      const detail = await conflictFile(path, commitRev(view.commit.commitId), view.path);
      const lines = detail.file.kind === "content" || detail.file.kind === "add-add";
      if (lines && !detail.file.truncated) {
        conflict = toConflictFile(detail.file);
      }
    }
  } catch (error) {
    return (
      <Empty className="border border-dashed border-border bg-card">
        <EmptyHeader>
          <EmptyTitle>Nothing to show here</EmptyTitle>
          <EmptyDescription>{error instanceof Error ? error.message : String(error)}</EmptyDescription>
        </EmptyHeader>
      </Empty>
    );
  }
  return (
    <div className="flex min-w-0 flex-col gap-3">
      <FilesBreadcrumb path={path} view={view} />
      <CommitLine commit={view.commit} />
      {view.entries ? (
        <Entries path={path} view={view} />
      ) : (
        view.file &&
        (conflict ? (
          <ConflictView file={conflict} changeId={view.commit.changeId} />
        ) : (
          <FileContent path={path} view={view} file={view.file} />
        ))
      )}
    </div>
  );
}

/** The link to `file` of the revision of `view`. */
function filesHref(path: string, view: PathView, file: string) {
  return projectHref(path, "files", view.rev, ...file.split("/").filter(Boolean));
}

function FilesBreadcrumb({ path, view }: { path: string; view: PathView }) {
  const parts = view.path === "" ? [] : view.path.split("/");
  return (
    <div className="flex min-w-0 flex-wrap items-center gap-2">
      <Badge tone="neutral" size="sm">
        <span className="font-mono">{view.rev}</span>
      </Badge>
      <Breadcrumb>
        <BreadcrumbList>
          <BreadcrumbItem>
            {parts.length === 0 ? (
              <BreadcrumbPage className="font-mono">{path}</BreadcrumbPage>
            ) : (
              <BreadcrumbLink href={filesHref(path, view, "")} className="font-mono">
                {path}
              </BreadcrumbLink>
            )}
          </BreadcrumbItem>
          {parts.map((part, index) => (
            <BreadcrumbItem key={index}>
              <BreadcrumbSeparator />
              {index === parts.length - 1 ? (
                <BreadcrumbPage className="font-mono">{part}</BreadcrumbPage>
              ) : (
                <BreadcrumbLink href={filesHref(path, view, parts.slice(0, index + 1).join("/"))} className="font-mono">
                  {part}
                </BreadcrumbLink>
              )}
            </BreadcrumbItem>
          ))}
        </BreadcrumbList>
      </Breadcrumb>
    </div>
  );
}

/** The commit a page shows: its change ID, the first line of its description, author and time. */
export function CommitLine({ commit }: { commit: CommitSummary }) {
  const title = commit.description.split("\n")[0] || "(no description set)";
  return (
    <Card size="sm" className="flex-row items-center gap-3 px-3 py-2 text-caption">
      <ChangeId id={commit.changeId} prefixLength={commit.changePrefixLen} className="shrink-0" />
      <span className="shrink-0 font-mono text-muted-foreground">
        {commit.commitId.slice(0, Math.max(8, commit.commitPrefixLen))}
      </span>
      <span title={commit.description} className="min-w-0 flex-1 truncate text-foreground">
        {title}
      </span>
      {commit.conflicted && (
        <Badge tone="warning" size="sm">
          Conflicted
        </Badge>
      )}
      <span className="shrink-0 text-muted-foreground">{commit.author.name || commit.author.email}</span>
      <time dateTime={commit.author.timestamp} className="shrink-0 text-muted-foreground" suppressHydrationWarning>
        {new Date(commit.author.timestamp).toLocaleString()}
      </time>
    </Card>
  );
}

function Entries({ path, view }: { path: string; view: PathView }) {
  const entries = view.entries ?? [];
  if (entries.length === 0) {
    return (
      <Empty className="border border-dashed border-border bg-card">
        <EmptyHeader>
          <EmptyTitle>Empty directory</EmptyTitle>
          <EmptyDescription>This revision has no files here.</EmptyDescription>
        </EmptyHeader>
      </Empty>
    );
  }
  const base = view.path === "" ? "" : `${view.path}/`;
  return (
    <Card size="sm" className="gap-0 p-0">
      <ul className="divide-y divide-border">
        {entries.map((entry) => (
          <li key={entry.name}>
            <a
              href={filesHref(path, view, base + entry.name)}
              className="flex items-center gap-2 px-3 py-2 text-label text-foreground hover:bg-secondary/50"
            >
              <HugeiconsIcon
                icon={ENTRY_ICONS[entry.kind]}
                strokeWidth={1.8}
                className={entry.kind === "conflict" ? "size-4 text-conflict" : "size-4 text-muted-foreground"}
              />
              <span className="font-mono">{entry.name}</span>
              {entry.executable && <span className="text-caption text-muted-foreground">executable</span>}
              {entry.kind === "conflict" && (
                <Badge tone="warning" size="sm">
                  Conflict
                </Badge>
              )}
            </a>
          </li>
        ))}
      </ul>
      {view.entriesTruncated && (
        <p className="border-t px-3 py-2 text-caption text-muted-foreground">
          Showing the first {entries.length} entries of this directory.
        </p>
      )}
    </Card>
  );
}

function FileContent({ path, view, file }: { path: string; view: PathView; file: File }) {
  const raw = rawHref(path, view.commit.commitId, view.path);
  const name = view.path.split("/").at(-1) ?? view.path;
  return (
    <Card size="sm" className="gap-0 overflow-hidden p-0">
      <div className="flex items-center gap-3 border-b px-3 py-2 text-caption text-muted-foreground">
        <span className="font-mono text-foreground">{name}</span>
        <span>{formatSize(file.size)}</span>
        {file.executable && <span>executable</span>}
        {file.kind === "conflict" && (
          <Badge tone="warning" size="sm">
            Conflicted
          </Badge>
        )}
        {file.kind !== "submodule" && !file.tooLarge && (
          <a href={raw} className="ms-auto text-accent">
            Raw
          </a>
        )}
      </div>
      <FileBody view={view} file={file} raw={raw} />
    </Card>
  );
}

function FileBody({ view, file, raw }: { view: PathView; file: File; raw: string }) {
  if (file.kind === "symlink") {
    const target = file.symlinkTarget ?? "";
    return (
      <p className="px-3 py-2 text-label">
        Symbolic link to <span className="font-mono">{target}</span>
      </p>
    );
  }
  if (file.kind === "submodule") {
    return (
      <p className="px-3 py-2 text-label">
        Git submodule at commit <span className="font-mono">{file.submoduleCommit}</span>
      </p>
    );
  }
  if (IMAGE.test(view.path) && file.kind !== "conflict") {
    return (
      <div className="flex justify-center bg-secondary/30 p-4">
        <img src={raw} alt={view.path} className="max-h-[70vh] max-w-full" />
      </div>
    );
  }
  if (file.kindConflict) {
    return (
      <div className="flex flex-col">
        <p className="px-3 py-2 text-label text-muted-foreground">
          The sides of this conflict are different kinds of entries, so it has no file text. jj describes it as:
        </p>
        <pre className="overflow-x-auto border-t px-3 py-2 font-mono text-[13px]/[20px] whitespace-pre-wrap text-foreground">
          {file.text}
        </pre>
      </div>
    );
  }
  if (file.tooLarge) {
    return (
      <p className="px-3 py-2 text-label text-muted-foreground">
        This conflict is too large to show: its files together have {formatSize(file.size)}.
      </p>
    );
  }
  if (file.text === null) {
    return (
      <p className="px-3 py-2 text-label text-muted-foreground">
        Binary file.{" "}
        <a href={raw} className="text-accent">
          Download it
        </a>
      </p>
    );
  }
  return (
    <>
      <FileView path={view.path} text={file.text} />
      {file.truncated && (
        <p className="border-t px-3 py-2 text-caption text-muted-foreground">
          Showing the first {formatSize(file.text.length)} of {formatSize(file.size)}.{" "}
          <a href={raw} className="text-accent">
            View the whole file
          </a>
        </p>
      )}
    </>
  );
}

function formatSize(bytes: number) {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
}
