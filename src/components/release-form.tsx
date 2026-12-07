"use client";

import * as React from "react";
import {
  type ReleaseBuild,
  type ReleasePackage,
  deleteReleaseDraft,
  releaseBuilds,
  saveRelease,
} from "$/releases";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { projectHref, releaseHref } from "@/lib/project-route";

/** The commit a revision named when the page was rendered. */
export type RevisionPreview = {
  revision: string;
  changeId: string;
  changePrefixLen: number;
  description: string;
  conflicted: boolean;
};

type Draft = { tag: string; title: string; notes: string; revision: string; packages: ReleasePackage[] };

type Action = "draft" | "publish" | "delete";

/**
 * The release form: a tag, the revision it tags, a title, and Markdown notes, saved as a draft or
 * published. The preview of the revision holds only while the revision is the one it was resolved
 * for; publishing resolves it again.
 */
export function ReleaseForm({
  path,
  draft,
  lastTag,
  preview,
}: {
  path: string;
  draft: Draft | null;
  lastTag: string | null;
  preview: RevisionPreview | null;
}) {
  const [tag, setTag] = React.useState(draft?.tag ?? "");
  const [revision, setRevision] = React.useState(draft?.revision ?? "trunk()");
  const [title, setTitle] = React.useState(draft?.title ?? "");
  const [notes, setNotes] = React.useState(draft?.notes ?? "");
  const [selected, setSelected] = React.useState<ReleasePackage[]>(draft?.packages ?? []);
  const [available, setAvailable] = React.useState<ReleaseBuild[]>([]);
  const [pending, setPending] = React.useState<Action | null>(null);
  const [error, setError] = React.useState<string | null>(null);
  const lock = React.useRef(false);

  // The packages a build of the current revision produced. A selected package the list lacks
  // still shows, so a maintainer sees a stale selection rather than losing it silently.
  const trimmed = revision.trim();
  React.useEffect(() => {
    let cancelled = false;
    releaseBuilds(path, trimmed)
      .then((builds) => {
        if (!cancelled) setAvailable(builds);
      })
      .catch(() => {
        if (!cancelled) setAvailable([]);
      });
    return () => {
      cancelled = true;
    };
  }, [path, trimmed]);

  const choices = React.useMemo(() => {
    const key = (build: { attr: string; system: string }) => `${build.system}/${build.attr}`;
    const known = new Set(available.map(key));
    const extra = selected
      .filter((package_) => !known.has(key(package_)))
      .map((package_) => ({ ...package_, ready: false, size: null, sha256: null }) as ReleaseBuild);
    return [...available, ...extra];
  }, [available, selected]);

  function toggle(build: { attr: string; system: string }, on: boolean) {
    setSelected((current) =>
      on
        ? [...current, { attr: build.attr, system: build.system }]
        : current.filter((package_) => !(package_.attr === build.attr && package_.system === build.system)),
    );
  }

  async function run(action: Action, body: () => Promise<string>) {
    if (lock.current) return;
    lock.current = true;
    setPending(action);
    setError(null);
    try {
      window.location.assign(await body());
    } catch (error) {
      setError(error instanceof Error ? error.message : String(error));
      lock.current = false;
      setPending(null);
    }
  }

  function save(publish: boolean) {
    if (!tag.trim()) return setError("A release needs a tag.");
    if (!title.trim()) return setError("A release needs a title.");
    void run(publish ? "publish" : "draft", async () => {
      const saved = await saveRelease(
        path,
        draft?.tag ?? null,
        tag.trim(),
        revision.trim(),
        title.trim(),
        notes,
        selected,
        publish,
      );
      return publish ? releaseHref(path, saved.tag) : projectHref(path, "/releases");
    });
  }

  function discard() {
    if (!draft) return;
    void run("delete", async () => {
      await deleteReleaseDraft(path, draft.tag);
      return projectHref(path, "/releases");
    });
  }

  const shown = preview && preview.revision === revision.trim() ? preview : null;
  return (
    <form
      onSubmit={(event) => {
        event.preventDefault();
        save(true);
      }}
      className="flex min-w-0 flex-col"
    >
      <Card className="gap-4 p-[18px]">
        <div className="grid min-w-0 gap-4 md:grid-cols-2">
          <div className="flex min-w-0 flex-col gap-1.5">
            <div className="flex items-center gap-1.5">
              <Label htmlFor="release-tag">Tag</Label>
              {lastTag && <span className="ms-auto text-caption text-muted-foreground">last: {lastTag}</span>}
            </div>
            <Input
              id="release-tag"
              value={tag}
              onChange={(event) => setTag(event.target.value)}
              placeholder="v1.0.0"
              maxLength={255}
              autoComplete="off"
              autoCapitalize="none"
              spellCheck={false}
              required
              className="font-mono"
            />
          </div>
          <div className="flex min-w-0 flex-col gap-1.5">
            <Label htmlFor="release-revision">Release this change</Label>
            <Input
              id="release-revision"
              value={revision}
              onChange={(event) => setRevision(event.target.value)}
              placeholder="trunk()"
              autoComplete="off"
              autoCapitalize="none"
              spellCheck={false}
              aria-describedby="release-revision-preview"
              className="font-mono"
            />
            <p id="release-revision-preview" className="min-w-0 truncate text-caption text-muted-foreground">
              {shown ? (
                <>
                  <span className="font-mono text-foreground">{shown.changeId.slice(0, 8)}</span> ·{" "}
                  {shown.description || "(no description set)"}
                  {shown.conflicted && <span className="text-destructive"> · ✕ conflicted</span>}
                </>
              ) : (
                "Resolved to one change when you publish."
              )}
            </p>
          </div>
        </div>

        <div className="flex min-w-0 flex-col gap-1.5">
          <Label htmlFor="release-title">Title</Label>
          <Input
            id="release-title"
            value={title}
            onChange={(event) => setTitle(event.target.value)}
            placeholder="What this release brings, in a few words"
            maxLength={200}
            required
          />
        </div>

        <div className="flex min-w-0 flex-col gap-1.5">
          <div className="flex items-center gap-1.5">
            <Label htmlFor="release-notes">Notes</Label>
            <span className="ms-auto text-caption text-muted-foreground">Markdown</span>
          </div>
          <Textarea
            id="release-notes"
            value={notes}
            onChange={(event) => setNotes(event.target.value)}
            rows={6}
            maxLength={50_000}
            placeholder={"## What’s new\n- …"}
            className="font-mono"
          />
        </div>

        <div className="flex min-w-0 flex-col gap-2">
          <span className="text-label font-bold">Downloads</span>
          <div className="flex min-w-0 items-center gap-2.5 rounded-md border bg-muted px-3 py-2 text-caption">
            <span className="font-mono font-bold text-foreground">Source archive</span>
            <span className="min-w-0 flex-1 truncate text-muted-foreground">.tar.gz of the tagged tree</span>
            <span className="font-mono text-muted-foreground">any</span>
          </div>
          {choices.length > 0 && (
            <fieldset className="flex min-w-0 flex-col gap-1.5">
              <legend className="text-caption text-muted-foreground">
                Packages built at this revision · each pins its NAR at publish
              </legend>
              {choices.map((build) => {
                const key = `${build.system}/${build.attr}`;
                return (
                  <label
                    key={key}
                    className="flex min-w-0 items-center gap-2.5 rounded-md border bg-card px-3 py-2 text-caption"
                  >
                    <Checkbox
                      checked={selected.some(
                        (package_) => package_.attr === build.attr && package_.system === build.system,
                      )}
                      onCheckedChange={(checked) => toggle(build, checked === true)}
                    />
                    <span className="min-w-0 flex-1 truncate font-mono font-bold text-foreground">
                      {build.attr}
                    </span>
                    <span className="font-mono text-muted-foreground">{build.system}</span>
                    {!build.ready && <span className="text-destructive">no build yet</span>}
                  </label>
                );
              })}
            </fieldset>
          )}
          {choices.length === 0 && (
            <p className="text-caption text-muted-foreground">
              No package build of this revision yet; the source archive is the only download.
            </p>
          )}
        </div>

        {error && (
          <p role="alert" className="text-caption text-destructive">
            {error}
          </p>
        )}
        <div className="flex flex-wrap items-center gap-2 pt-1">
          <p className="me-auto min-w-0 text-caption text-muted-foreground">
            Publishing tags the change and builds its source archive; the release is live at
            once.
          </p>
          {draft && (
            <Button
              type="button"
              variant="ghost"
              disabled={pending !== null}
              status={pending === "delete" ? "loading" : undefined}
              onClick={discard}
            >
              Delete draft
            </Button>
          )}
          <Button
            type="button"
            variant="secondary"
            disabled={pending !== null}
            status={pending === "draft" ? "loading" : undefined}
            onClick={() => save(false)}
          >
            Save draft
          </Button>
          <Button type="submit" disabled={pending !== null} status={pending === "publish" ? "loading" : undefined}>
            Publish release
          </Button>
        </div>
      </Card>
    </form >
  );
}
