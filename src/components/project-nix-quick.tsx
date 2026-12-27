"use client";

import * as React from "react";
import type { ProjectRefs } from "$/reads";
import { useOrigin } from "@/components/shell/clone";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { shellWord, tomlKey, tomlString } from "@/lib/commands";
import { formatSize, plural, shortId } from "@/lib/format";
import { commitRev, compareHref, flakeUrl, projectHref } from "@/lib/project-route";
import { refRevset } from "@/lib/revset";

/**
 * Compact Quick-Use bar and cached-build badge rendered inside the Project Overview's Flake/Tack
 * card so visitors can immediately copy a `nix run` / `nix develop` / Tack pin command.
 */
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
  const [copied, setCopied] = React.useState<string | null>(null);
  const repoName = path.split("/").at(-1) || "project";
  const url = origin === null ? null : flakeUrl(origin, path, commit);
  const run = url === null ? "" : `nix run ${shellWord(url)}`;
  const develop = url === null ? "" : `nix develop ${shellWord(url)}`;

  const copy = (id: string, text: string) => {
    void navigator.clipboard.writeText(text).then(() => {
      setCopied(id);
      window.setTimeout(() => setCopied(null), 1600);
    });
  };

  return (
    <div className="flex min-w-0 flex-wrap items-center gap-1.5 pt-0.5">
      {buildCount > 0 && (
        <Badge tone="outline" size="sm">
          {buildCount} cached {plural(buildCount, "build")} · {formatSize(buildsBytes)}
        </Badge>
      )}
      {url !== null && hasFlake && (
        <>
          <button
            type="button"
            onClick={() => copy("run", run)}
            className="rounded border border-border bg-card-muted px-1.5 py-0.5 font-mono text-[11px]/[14px] text-muted-foreground hover:border-foreground hover:text-foreground"
            title={`Copy: ${run}`}
          >
            {copied === "run" ? "copied ✓" : "nix run"}
          </button>
          <button
            type="button"
            onClick={() => copy("dev", develop)}
            className="rounded border border-border bg-card-muted px-1.5 py-0.5 font-mono text-[11px]/[14px] text-muted-foreground hover:border-foreground hover:text-foreground"
            title={`Copy: ${develop}`}
          >
            {copied === "dev" ? "copied ✓" : "nix develop"}
          </button>
        </>
      )}
      {url !== null && !hasFlake && (
        <button
          type="button"
          onClick={() => copy("tack", `[inputs.${tomlKey(repoName)}]\nurl = ${tomlString(url)}\ntype = "fetch"`)}
          className="rounded border border-border bg-card-muted px-1.5 py-0.5 font-mono text-[11px]/[14px] text-muted-foreground hover:border-foreground hover:text-foreground"
          title="Copy Tack [inputs] snippet"
        >
          {copied === "tack" ? "copied ✓" : "copy tack pin"}
        </button>
      )}
    </div>
  );
}

const refSelectClass =
  "h-7 min-w-0 flex-1 truncate sm:max-w-64 rounded-md border border-input bg-background px-2 font-mono text-caption text-foreground focus-visible:outline-2 focus-visible:outline-ring";

/**
 * Revision switcher (bookmarks & tags) and "Compare with…" picker for the `/flake` header. Each
 * opens on its button, so that the arrow keys can go through the choices.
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
