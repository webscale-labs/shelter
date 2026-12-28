"use client";

import * as React from "react";
import type { ProjectRefs } from "$/reads";
import { useOrigin } from "@/components/shell/clone";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { CopyTextButton } from "@/components/ui/copy-button";
import { shellWord, tomlKey, tomlString } from "@/lib/commands";
import { formatSize, plural, shortId } from "@/lib/format";
import { commitRev, compareHref, flakeUrl, projectHref } from "@/lib/project-route";
import { refRevset } from "@/lib/revset";

const chipClass =
  "rounded border border-border bg-card-muted px-1.5 py-0.5 font-mono text-[11px]/[14px] text-muted-foreground hover:border-foreground hover:text-foreground";

/** The Nix commands of the overview's flake card, to copy, and how many builds the cache has. */
export function OverviewNixQuickUse({
  path,
  commit,
  hasFlake,
  buildCount,
  buildsBytes,
}: {
  path: string;
  commit: string;
  /** Else the project is a Tack pinset. */
  hasFlake: boolean;
  buildCount: number;
  buildsBytes: number;
}) {
  const origin = useOrigin();
  const repoName = path.split("/").at(-1) || "project";
  const url = origin === null ? null : flakeUrl(origin, path, commit);

  return (
    <div className="flex min-w-0 flex-wrap items-center gap-1.5 pt-0.5">
      {buildCount > 0 && (
        <Badge tone="outline" size="sm">
          {buildCount} cached {plural(buildCount, "build")} · {formatSize(buildsBytes)}
        </Badge>
      )}
      {url !== null && hasFlake && ["nix run", "nix develop"].map((command) => (
        <CopyTextButton
          key={command}
          value={`${command} ${shellWord(url)}`}
          className={chipClass}
          title={`Copy: ${command} ${shellWord(url)}`}
        >
          {command}
        </CopyTextButton>
      ))}
      {url !== null && !hasFlake && (
        <CopyTextButton
          value={`[inputs.${tomlKey(repoName)}]\nurl = ${tomlString(url)}\ntype = "fetch"`}
          className={chipClass}
          title="Copy Tack [inputs] snippet"
        >
          copy tack pin
        </CopyTextButton>
      )}
    </div>
  );
}

const refSelectClass =
  "h-7 min-w-0 flex-1 truncate sm:max-w-64 rounded-md border border-input bg-background px-2 font-mono text-caption text-foreground focus-visible:outline-2 focus-visible:outline-ring";

/**
 * The choice of another revision of the Flake page, and of one to compare this with. Each opens on
 * its button, so that the arrow keys can go through the choices.
 */
export function FlakeRevisionBar({
  path,
  currentRev,
  currentCommit,
  refs,
}: {
  path: string;
  currentRev: string;
  currentCommit: string;
  refs: ProjectRefs | null;
}) {
  const bookmarks = refs?.bookmarks.map((ref) => ref.name) ?? [];
  const tags = refs?.tags.map((ref) => ref.name) ?? [];
  const known = currentRev === "trunk()" || [...bookmarks, ...tags].some((name) => refRevset(name) === currentRev);
  const [revision, setRevision] = React.useState(currentRev);
  const [from, setFrom] = React.useState("");
  if (bookmarks.length + tags.length === 0) return null;

  const show = (event: React.FormEvent) => {
    event.preventDefault();
    if (revision === currentRev) return;
    window.location.href =
      revision === "trunk()" ? projectHref(path, "/flake") : projectHref(path, "/flake/[...rev]", { rev: [revision] });
  };
  const compare = (event: React.FormEvent) => {
    event.preventDefault();
    if (from === "") return;
    window.location.href = compareHref(path, { from, to: currentRev, toId: currentCommit, tab: "files" });
  };

  return (
    <div className="flex min-w-0 flex-wrap items-center gap-x-4 gap-y-2 text-caption">
      <form onSubmit={show} className="flex max-w-full min-w-0 items-center gap-1.5">
        <label className="flex min-w-0 items-center gap-1.5 text-muted-foreground">
          <span className="shrink-0">Revision</span>
          <select
            aria-label="Nix revision"
            value={revision}
            onChange={(event) => setRevision(event.target.value)}
            className={refSelectClass}
          >
            {!known && (
              <option value={currentRev}>
                {currentRev === commitRev(currentCommit) ? shortId(currentCommit) : currentRev.slice(0, 12)}
              </option>
            )}
            <option value="trunk()">trunk</option>
            <RefOptions bookmarks={bookmarks} tags={tags} />
          </select>
        </label>
        <Button type="submit" size="sm" variant="secondary" disabled={revision === currentRev}>
          Show
        </Button>
      </form>

      <form onSubmit={compare} className="flex max-w-full min-w-0 items-center gap-1.5">
        <label className="flex min-w-0 items-center gap-1.5 text-muted-foreground">
          <span className="shrink-0">Compare with</span>
          <select
            aria-label="Compare Nix revision with another ref"
            value={from}
            onChange={(event) => setFrom(event.target.value)}
            className={refSelectClass}
          >
            <option value="">Select ref…</option>
            {currentRev !== "trunk()" && <option value="trunk()">trunk</option>}
            <RefOptions
              bookmarks={bookmarks.filter((name) => refRevset(name) !== currentRev)}
              tags={tags.filter((name) => refRevset(name) !== currentRev)}
            />
          </select>
        </label>
        <Button type="submit" size="sm" variant="secondary" disabled={from === ""}>
          Compare
        </Button>
      </form>
    </div>
  );
}

function RefOptions({ bookmarks, tags }: { bookmarks: string[]; tags: string[] }) {
  const groups = [
    { label: "Bookmarks", names: bookmarks },
    { label: "Tags", names: tags },
  ];
  return groups.map(({ label, names }) =>
    names.length === 0 ? null : (
      <optgroup key={label} label={label}>
        {names.map((name) => (
          <option key={name} value={refRevset(name)}>
            {name}
          </option>
        ))}
      </optgroup>
    ),
  );
}
