import GitMergeIcon from "@hugeicons/core-free-icons/GitMergeIcon";
import LinkSquare02Icon from "@hugeicons/core-free-icons/LinkSquare02Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { type FileView as File, type PathView, type TreeEntry } from "$/reads";
import { EmptyState } from "@/components/empty-state";
import { FileIcon, entryIcons } from "@/components/file-icon";
import { FileName } from "@/components/file-name";
import { FileView } from "@/components/file-view";
import { Badge } from "@/components/ui/badge";
import { Card } from "@/components/ui/card";
import { CopyRawButton } from "@/components/copy-raw-button";
import { formatSize } from "@/lib/format";
import { codeHref, rawHref, type SearchParams } from "@/lib/project-route";
import { cn } from "@/lib/utils";

/** The icon of `entry` (see `entryIcons`); a conflict gets the merge glyph. */
function EntryIcon({ entry }: { entry: TreeEntry }) {
  const icons = entryIcons(entry);
  if (icons === null) {
    return <HugeiconsIcon icon={GitMergeIcon} strokeWidth={1.8} className="size-4 shrink-0 text-conflict" />;
  }
  return <FileIcon icon={icons.icon} />;
}

const IMAGE = /\.(png|jpe?g|gif|webp|avif|ico|svg)$/i;

/**
 * The entries of the directory `view`, each a link to its path at the same revision with the
 * query `search` (the Changes rail's), when there is one.
 */
export function Entries({ path, view, search }: { path: string; view: PathView; search?: SearchParams }) {
  const entries = view.entries ?? [];
  if (entries.length === 0) {
    return <EmptyState title="Empty directory">This revision has no files here.</EmptyState>;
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
              <EntryIcon entry={entry} />
              <FileName className="font-mono">{entry.name}</FileName>
              {entry.executable && <span className="shrink-0 text-caption text-muted-foreground">executable</span>}
              {entry.kind === "conflict" && (
                <Badge tone="warning" size="sm" className="shrink-0">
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

/**
 * A file of the Code page: a header (its folders, each a link to its page at the same revision
 * with the query `search`, then its name, size, copy, and raw link) that stays in view while the
 * file scrolls, over the file's body.
 */
export function FileContent({
  path,
  view,
  file,
  search,
}: {
  path: string;
  view: PathView;
  file: File;
  search?: SearchParams;
}) {
  const raw = rawHref(path, view.commit.commitId, view.path);
  const parts = view.path.split("/");
  const name = parts.at(-1) ?? view.path;
  const folders = parts.slice(0, -1);
  return (
    // Nothing here clips the header: its border lies over the card's, which `overflow-*` on the
    // card would cut off (a second, inset top edge), so only the body rounds its corners.
    <Card size="sm" className="gap-0 p-0">
      {/* The header's own border matches the card's, so it still looks like the card's top once
          stuck. The sticky wrapper is page-colored: behind the header's rounded corners it hides
          the card's straight sides scrolling up, and its `before:` covers the 12px above (the
          gap to the change row, which it must not cover at rest), so no lines show there. */}
      <div className="sticky top-3 z-10 -mx-px -mt-px bg-background before:absolute before:inset-x-0 before:bottom-full before:h-3 before:bg-background">
      <div className="flex items-center gap-3 rounded-t-md border bg-card px-3 py-2 text-caption text-muted-foreground">
        <span className="flex min-w-0 font-mono">
          {/* The folders give way first: the breadcrumb above has them too. */}
          {folders.length > 0 && (
            <span className="min-w-[2ch] truncate">
              {folders.map((folder, index) => (
                <span key={index}>
                  <a
                    href={codeHref(path, view.rev, folders.slice(0, index + 1).join("/"), search)}
                    className="hover:text-foreground"
                  >
                    {folder}
                  </a>
                  /
                </span>
              ))}
            </span>
          )}
          <FileName className={cn("shrink-0 text-foreground", folders.length > 0 ? "max-w-[calc(100%-2ch)]" : "max-w-full")}>
            {name}
          </FileName>
        </span>
        <span className="shrink-0">{formatSize(file.size)}</span>
        {file.executable && <span className="shrink-0">executable</span>}
        {file.kind === "conflict" && (
          <Badge tone="warning" size="sm" className="shrink-0">
            Conflicted
          </Badge>
        )}
        {file.kind !== "submodule" && !file.tooLarge && (
          <div className="ms-auto flex shrink-0 items-center gap-1">
            {file.text !== null && !file.kindConflict && !IMAGE.test(view.path) && (
              <CopyRawButton href={raw} aria-label={`Copy ${name}`} />
            )}
            <a href={raw} target="_blank" rel="noreferrer" className="flex items-center gap-1 text-accent hover:text-accent-hover">
              Raw
              <HugeiconsIcon icon={LinkSquare02Icon} strokeWidth={2} aria-hidden className="size-3.5" />
            </a>
          </div>
        )}
      </div>
      </div>
      {/* `clip`, not `hidden`: the panel of a clicked symbol sticks to the bottom of the window. */}
      <div className="min-w-0 overflow-clip rounded-b-md">
        <FileBody path={path} view={view} file={file} raw={raw} />
      </div>
    </Card>
  );
}

function FileBody({ path, view, file, raw }: { path: string; view: PathView; file: File; raw: string }) {
  if (file.kind === "symlink") {
    const target = file.symlinkTarget ?? "";
    return (
      <p className="px-3 py-2 text-label wrap-anywhere">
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
      {/* Without the key, a selected line would stay selected in the next file. */}
      <FileView
        key={`${view.commit.commitId}:${view.path}`}
        path={view.path}
        text={file.text}
        scip={file.kind === "conflict" ? undefined : { projectPath: path, commitId: view.commit.commitId, rev: view.rev }}
      />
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
