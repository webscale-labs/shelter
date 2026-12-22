"use client";

import * as React from "react";
import ArrowDown01Icon from "@hugeicons/core-free-icons/ArrowDown01Icon";
import Tick02Icon from "@hugeicons/core-free-icons/Tick02Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { navigate } from "@treatjs/client";
import type { WikiRelease } from "$/wiki";

import { Time } from "@/components/time";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { LATEST_WIKI, hasUrl, projectHref, releaseWikiVersion, wikiHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

/**
 * Picks the version of the wiki, and keeps the page: the releases, trunk, and a field for any
 * change. `label` is the shown version, and `selected` the one to mark in the list.
 */
export function VersionSelector({
  path,
  label,
  selected,
  page,
  releases,
  moreReleases,
}: {
  path: string;
  label: string;
  selected: string;
  page: string;
  releases: WikiRelease[];
  moreReleases: boolean;
}) {
  const [open, setOpen] = React.useState(false);
  const [change, setChange] = React.useState("");
  const id = React.useId();
  const newest = releases[0];

  const option = (version: string, name: string, hint: React.ReactNode) => (
    <li key={version}>
      <a
        href={wikiHref(path, version, page)}
        aria-current={version === selected ? "true" : undefined}
        onClick={() => setOpen(false)}
        className={cn(
          "flex min-w-0 items-center gap-2 rounded-sm px-2 py-1.5 text-label focus-ring hover:bg-secondary/60 max-md:py-2.5",
          version === selected && "bg-secondary font-semibold",
        )}
      >
        <span className="min-w-0 flex-1 wrap-anywhere">{name}</span>
        <span className="shrink-0 text-caption font-normal text-muted-foreground">{hint}</span>
        {version === selected && <HugeiconsIcon icon={Tick02Icon} strokeWidth={2} aria-hidden className="size-4 shrink-0" />}
      </a>
    </li>
  );

  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger
        render={<Button variant="secondary" size="lg" className="w-full min-w-0 justify-between px-3 text-label" aria-label={`Wiki version: ${label}`} />}
      >
        <span className="min-w-0 truncate">{label}</span>
        <HugeiconsIcon icon={ArrowDown01Icon} strokeWidth={2} aria-hidden />
      </PopoverTrigger>
      <PopoverContent align="start" aria-label="Wiki version" className="w-(--anchor-width) min-w-64 gap-0 p-1.5">
        {newest && (
          <>
            <h2 id={`${id}-releases`} className="px-2 pt-1 pb-1 text-caption tracking-wide text-muted-foreground uppercase">
              Releases
            </h2>
            <ul aria-labelledby={`${id}-releases`} className="max-h-72 overflow-y-auto">
              {option(LATEST_WIKI, "Latest", newest.tag)}
              {releases.map((release) =>
                option(
                  releaseWikiVersion(release.tag),
                  release.tag,
                  release.hasVersion ? release.publishedAt && <Time value={release.publishedAt} format="date" /> : "no wiki version",
                ),
              )}
            </ul>
            {moreReleases && (
              <p className="px-2 py-1 text-caption text-muted-foreground">
                The newest {releases.length}. See{" "}
                <a href={projectHref(path, "/releases")} className="text-accent">all releases</a>.
              </p>
            )}
          </>
        )}
        <ul aria-label="Without a release" className={cn(newest && "mt-1.5 border-t pt-1.5")}>
          {option("trunk", "trunk", "unreleased")}
        </ul>
        <form
          className="mt-1.5 flex flex-col gap-1.5 border-t px-2 pt-2.5 pb-1"
          onSubmit={(event) => {
            event.preventDefault();
            const version = change.trim();
            if (version === "" || !hasUrl(version)) return;
            setOpen(false);
            setChange("");
            void navigate(wikiHref(path, version, page));
          }}
        >
          <label htmlFor={id} className="text-caption tracking-wide text-muted-foreground uppercase">
            Change ID
          </label>
          <div className="flex gap-1.5">
            <Input
              id={id}
              value={change}
              onChange={(event) => setChange(event.target.value)}
              placeholder="e.g. zkmwnhqn"
              autoComplete="off"
              autoCapitalize="none"
              spellCheck={false}
              className="min-w-0 flex-1 font-mono"
            />
            <Button type="submit" variant="secondary">
              Go
            </Button>
          </div>
        </form>
      </PopoverContent>
    </Popover>
  );
}
