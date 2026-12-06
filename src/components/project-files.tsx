import GitMergeIcon from "@hugeicons/core-free-icons/GitMergeIcon";
import { HugeiconsIcon } from "@hugeicons/react";
import { type CommitSummary, type EntryKind, type FileView as File, type PathView } from "$/reads";
import { FileIcon, fileIconName } from "@/components/file-icon";
import type { FileIconName } from "@/components/file-icons.generated";
import { FileView } from "@/components/file-view";
import { Age } from "@/components/project-overview";
import { Avatar, AvatarFallback } from "@/components/ui/avatar";
import { Badge } from "@/components/ui/badge";
import { Card } from "@/components/ui/card";
import { ChangeId } from "@/components/ui/change-id";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { codeHref, rawHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

/** The icon of each entry kind that isn't a file by its name. A conflict gets the warning glyph. */
const ENTRY_ICONS: Record<Exclude<EntryKind, "file" | "conflict">, FileIconName> = {
  directory: "_folder",
  symlink: "symlink",
  submodule: "folder_git",
};

const IMAGE = /\.(png|jpe?g|gif|webp|avif|ico|svg)$/i;

/**
 * The change a page shows: its author, change ID, commit ID, the first line of its description,
 * and when it was authored. With `href`, the whole row links there (its description is the link,
 * stretched over the row; the change ID still copies) and ends with "View change →".
 */
export function CommitLine({ commit, href }: { commit: CommitSummary; href?: string }) {
  const title = commit.description.split("\n")[0] || "(no description set)";
  const author = commit.author.name || commit.author.email;
  return (
    <Card
      size="sm"
      className={cn(
        "relative flex-row items-center gap-3 px-3 py-2 text-caption",
        href && "group/commit focus-ring outline-transparent hover:bg-secondary/50 has-[a:focus-visible]:outline-ring",
      )}
    >
      <Avatar size="sm" className="max-sm:hidden">
        <AvatarFallback>{author.slice(0, 1)}</AvatarFallback>
      </Avatar>
      <span className="shrink-0 font-bold text-foreground max-sm:hidden">{author}</span>
      <ChangeId id={commit.changeId} prefixLength={commit.changePrefixLen} className="relative z-10 shrink-0" />
      <span className="shrink-0 font-mono text-muted-foreground max-md:hidden">
        {commit.commitId.slice(0, Math.max(8, commit.commitPrefixLen))}
      </span>
      {href ? (
        <a
          href={href}
          title={commit.description}
          className="min-w-0 flex-1 truncate text-foreground outline-none after:absolute after:inset-0 after:rounded-[inherit]"
        >
          {title}
        </a>
      ) : (
        <span title={commit.description} className="min-w-0 flex-1 truncate text-foreground">
          {title}
        </span>
      )}
      {commit.conflicted && (
        <Badge tone="warning" size="sm">
          Conflicted
        </Badge>
      )}
      <span className="shrink-0 text-muted-foreground">
        <Age timestamp={commit.author.timestamp} />
      </span>
      {href && (
        <span aria-hidden className="shrink-0 text-accent group-hover/commit:text-accent-hover">
          View change →
        </span>
      )}
    </Card>
  );
}

/**
 * The entries of the directory `view`, each a link to its path at the same revision with the
 * query `search` (the Changes rail's), when there is one.
 */
export function Entries({ path, view, search }: { path: string; view: PathView; search?: { toString(): string } }) {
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
              href={codeHref(path, view.rev, base + entry.name, search)}
              className="flex items-center gap-2 px-3 py-2 text-label text-foreground hover:bg-secondary/50"
            >
              {entry.kind === "conflict" ? (
                <HugeiconsIcon icon={GitMergeIcon} strokeWidth={1.8} className="size-4 text-conflict" />
              ) : (
                <FileIcon
                  icon={entry.kind === "file" ? fileIconName(entry.name, entry.executable) : ENTRY_ICONS[entry.kind]}
                />
              )}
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

export function FileContent({ path, view, file }: { path: string; view: PathView; file: File }) {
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
