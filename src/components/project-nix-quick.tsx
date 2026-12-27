"use client";

import * as React from "react";
import type { FlakeView, ProjectRefs } from "$/reads";
import { useOrigin } from "@/components/shell/clone";
import { Badge } from "@/components/ui/badge";
import { formatSize, plural, shortId } from "@/lib/format";
import { commitRev, compareHref, projectHref } from "@/lib/project-route";

/**
 * Compact Quick-Use bar and cached-build badge rendered inside the Project Overview's Flake/Tack
 * card so visitors can immediately copy a `nix run` / `nix develop` / Tack pin command.
 */
export function OverviewNixQuickUse({ path, flake }: { path: string; flake: FlakeView }) {
  const origin = useOrigin();
  const [copied, setCopied] = React.useState<string | null>(null);
  const hasFlake = flake.nix !== null;
  const repoName = path.split("/").at(-1) || "project";
  const url =
    origin === null ? null : `git+${origin}${projectHref(path)}.git?rev=${flake.commit.commitId}`;

  const copy = (id: string, text: string) => {
    void navigator.clipboard.writeText(text).then(() => {
      setCopied(id);
      window.setTimeout(() => setCopied(null), 1600);
    });
  };

  return (
    <div className="flex min-w-0 flex-wrap items-center gap-1.5 pt-0.5">
      {flake.cacheSummary.buildCount > 0 && (
        <Badge tone="outline" size="sm">
          {flake.cacheSummary.buildCount} cached {plural(flake.cacheSummary.buildCount, "build")} ·{" "}
          {formatSize(flake.cacheSummary.buildsBytes)}
        </Badge>
      )}
      {url !== null && hasFlake && (
        <>
          <button
            type="button"
            onClick={() => copy("run", `nix run "${url}"`)}
            className="rounded border border-border bg-card-muted px-1.5 py-0.5 font-mono text-[11px]/[14px] text-muted-foreground hover:border-foreground hover:text-foreground"
            title={`Copy: nix run "${url}"`}
          >
            {copied === "run" ? "copied ✓" : "nix run"}
          </button>
          <button
            type="button"
            onClick={() => copy("dev", `nix develop "${url}"`)}
            className="rounded border border-border bg-card-muted px-1.5 py-0.5 font-mono text-[11px]/[14px] text-muted-foreground hover:border-foreground hover:text-foreground"
            title={`Copy: nix develop "${url}"`}
          >
            {copied === "dev" ? "copied ✓" : "nix develop"}
          </button>
        </>
      )}
      {url !== null && !hasFlake && flake.tack !== null && (
        <button
          type="button"
          onClick={() => copy("tack", `[inputs.${repoName}]\nurl = "${url}"\ntype = "fetch"`)}
          className="rounded border border-border bg-card-muted px-1.5 py-0.5 font-mono text-[11px]/[14px] text-muted-foreground hover:border-foreground hover:text-foreground"
          title="Copy Tack [inputs] snippet"
        >
          {copied === "tack" ? "copied ✓" : "copy tack pin"}
        </button>
      )}
    </div>
  );
}

/**
 * Revision switcher (bookmarks & tags) and "Compare with…" picker for the `/flake` header.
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
  if (!refs) return null;
  const bookmarks = refs.bookmarks.map((b) => b.name);
  const tags = refs.tags.map((t) => t.name);
  const choices = ["trunk()", ...bookmarks, ...tags];
  if (choices.length <= 1) return null;

  const isKnownChoice = choices.includes(currentRev);
  const switchValue = isKnownChoice ? currentRev : "__custom__";

  return (
    <div className="flex min-w-0 flex-wrap items-center gap-2 text-caption">
      <label className="flex items-center gap-1.5 text-muted-foreground">
        <span>Revision</span>
        <select
          aria-label="Switch Nix revision"
          value={switchValue}
          onChange={(event) => {
            const next = event.target.value;
            if (next === "__custom__") return;
            window.location.href =
              next === "trunk()"
                ? projectHref(path, "/flake")
                : projectHref(path, "/flake/[...rev]", { rev: [next] });
          }}
          className="h-7 rounded-md border border-input bg-background px-2 font-mono text-caption text-foreground focus-visible:outline-2 focus-visible:outline-ring"
        >
          {!isKnownChoice && (
            <option value="__custom__">{currentRev === commitRev(currentCommit) ? shortId(currentCommit) : currentRev.slice(0, 12)}</option>
          )}
          <option value="trunk()">trunk</option>
          {bookmarks.length > 0 && (
            <optgroup label="Bookmarks">
              {bookmarks.map((name) => (
                <option key={`bm:${name}`} value={name}>
                  {name}
                </option>
              ))}
            </optgroup>
          )}
          {tags.length > 0 && (
            <optgroup label="Tags">
              {tags.map((name) => (
                <option key={`tag:${name}`} value={name}>
                  {name}
                </option>
              ))}
            </optgroup>
          )}
        </select>
      </label>

      <label className="flex items-center gap-1.5 text-muted-foreground">
        <span>Compare with</span>
        <select
          aria-label="Compare Nix revision with another ref"
          defaultValue=""
          onChange={(event) => {
            const from = event.target.value;
            if (!from) return;
            window.location.href = compareHref(path, {
              from,
              to: currentRev,
              toId: currentCommit,
              tab: "files",
            });
          }}
          className="h-7 rounded-md border border-input bg-background px-2 font-mono text-caption text-foreground focus-visible:outline-2 focus-visible:outline-ring"
        >
          <option value="">Select ref…</option>
          {currentRev !== "trunk()" && <option value="trunk()">trunk</option>}
          {bookmarks
            .filter((name) => name !== currentRev)
            .map((name) => (
              <option key={`cmp-bm:${name}`} value={name}>
                {name}
              </option>
            ))}
          {tags
            .filter((name) => name !== currentRev)
            .map((name) => (
              <option key={`cmp-tag:${name}`} value={name}>
                {name}
              </option>
            ))}
        </select>
      </label>
    </div>
  );
}
