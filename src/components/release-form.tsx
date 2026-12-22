"use client";

import * as React from "react";
import { FormErrors, useField, useFieldArray, useForm } from "@treatjs/react";
import type { WikiVersion } from "$/release_pins";
import {
  type ReleaseBuild,
  type ReleasePackage,
  deleteReleaseDraft,
  releaseBuilds,
  saveRelease,
} from "$/releases";
import { FieldIssues } from "@/components/field-issues";
import { HiddenFields } from "@/components/hidden-fields";
import { errorMessage } from "@/components/problem";
import { WikiVersionField } from "@/components/release-wiki";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { shortId } from "@/lib/format";
import { projectHref } from "@/lib/project-route";

/** The commit a revision named when the page was rendered. */
export type RevisionPreview = {
  revision: string;
  changeId: string;
  changePrefixLen: number;
  /** The first line of its description (see `firstLine`). */
  description: string;
  conflicted: boolean;
};

type Draft = {
  tag: string;
  title: string;
  notes: string;
  revision: string;
  packages: ReleasePackage[];
  wiki: WikiVersion | null;
};

const samePackage = (a: ReleasePackage) => (b: ReleasePackage) => a.attr === b.attr && a.system === b.system;

/**
 * The release form: a tag, the revision it tags, a title, and Markdown notes, saved as a draft or
 * published. The preview of the revision holds only while the revision is the one it was resolved
 * for; publishing resolves it again. `wikiBookmarks` are the bookmarks of the project's wiki, or
 * `null` without one, which hides the wiki version.
 */
export function ReleaseForm({
  path,
  draft,
  lastTag,
  preview,
  wikiBookmarks,
}: {
  path: string;
  draft: Draft | null;
  lastTag: string | null;
  preview: RevisionPreview | null;
  wikiBookmarks: string[] | null;
}) {
  const form = useForm(saveRelease, {
    initial: {
      path,
      draft: draft?.tag ?? null,
      tag: draft?.tag ?? "",
      revision: draft?.revision ?? "trunk()",
      title: draft?.title ?? "",
      notes: draft?.notes ?? "",
      packages: draft?.packages ?? [],
      // A draft can keep the choice of a wiki that is deleted by now.
      wiki: (wikiBookmarks && draft?.wiki) || { kind: "tag", name: null },
      publish: true,
    },
  });
  const tag = useField(form.fields.tag);
  const revision = useField(form.fields.revision);
  const title = useField(form.fields.title);
  const notes = useField(form.fields.notes);
  const packages = useFieldArray(form.fields.packages);
  const publish = useField(form.fields.publish);
  // The selection as the checkboxes show it, in the order of the package list items.
  const [selected, setSelected] = React.useState<ReleasePackage[]>(draft?.packages ?? []);
  const [available, setAvailable] = React.useState<ReleaseBuild[]>([]);
  const [publishing, setPublishing] = React.useState(true);
  const [deleting, setDeleting] = React.useState(false);
  const [deleteError, setDeleteError] = React.useState<string | null>(null);
  const busy = form.pending || deleting;

  // The packages a build of the current revision produced. A selected package the list lacks
  // still shows, so a maintainer sees a stale selection rather than losing it silently.
  const trimmed = revision.value.trim();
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
    const extra = selected
      .filter((package_) => !available.some(samePackage(package_)))
      .map((package_) => ({ ...package_, ready: false, size: null, sha256: null }) as ReleaseBuild);
    return [...available, ...extra];
  }, [available, selected]);

  function toggle(build: ReleasePackage, on: boolean) {
    const package_ = { attr: build.attr, system: build.system };
    if (on) {
      packages.append(package_);
      setSelected((current) => [...current, package_]);
      return;
    }
    const index = selected.findIndex(samePackage(package_));
    const item = packages.items[index];
    if (index < 0 || !item) return;
    packages.remove(item.key);
    setSelected((current) => current.filter((_, at) => at !== index));
  }

  function save(publishNow: boolean) {
    setPublishing(publishNow);
    publish.set(publishNow);
    void form.submit();
  }

  async function discard() {
    if (!draft || busy) return;
    setDeleting(true);
    setDeleteError(null);
    try {
      await deleteReleaseDraft(path, draft.tag);
      window.location.assign(projectHref(path, "/releases"));
    } catch (error) {
      setDeleteError(errorMessage(error));
      setDeleting(false);
    }
  }

  const shown = preview && preview.revision === trimmed ? preview : null;
  return (
    <form
      {...form.props}
      onSubmit={(event) => {
        setPublishing(true);
        publish.set(true);
        form.props.onSubmit(event);
      }}
      className="flex min-w-0 flex-col"
    >
      {form.hidden}
      <HiddenFields fields={[form.fields.path, form.fields.draft]} checks={[form.fields.publish]} />
      {packages.items.map((item) => <HiddenFields key={item.key} fields={[item.fields.attr, item.fields.system]} />)}
      <Card className="gap-4 p-[18px]">
        <div className="grid min-w-0 gap-4 md:grid-cols-2">
          <div className="flex min-w-0 flex-col gap-1.5">
            <div className="flex items-center gap-1.5">
              <Label htmlFor={tag.id}>Tag</Label>
              {lastTag && <span className="ms-auto text-caption text-muted-foreground">last: {lastTag}</span>}
            </div>
            <Input
              {...tag.input({
                placeholder: "v1.0.0",
                maxLength: 255,
                autoComplete: "off",
                autoCapitalize: "none",
                spellCheck: false,
                required: true,
              })}
              className="font-mono"
            />
            <FieldIssues field={tag} />
          </div>
          <div className="flex min-w-0 flex-col gap-1.5">
            <Label htmlFor={revision.id}>Release this change</Label>
            <Input
              {...revision.input({
                placeholder: "trunk()",
                autoComplete: "off",
                autoCapitalize: "none",
                spellCheck: false,
                "aria-describedby": "release-revision-preview",
              })}
              className="font-mono"
            />
            <p id="release-revision-preview" className="min-w-0 truncate text-caption text-muted-foreground">
              {shown ? (
                <>
                  <span className="font-mono text-foreground">{shortId(shown.changeId)}</span> ·{" "}
                  {shown.description}
                  {shown.conflicted && <span className="text-destructive"> · ✕ conflicted</span>}
                </>
              ) : (
                "Resolved to one change when you publish."
              )}
            </p>
          </div>
        </div>

        <div className="flex min-w-0 flex-col gap-1.5">
          <Label htmlFor={title.id}>Title</Label>
          <Input
            {...title.input({
              placeholder: "What this release brings, in a few words",
              maxLength: 200,
              required: true,
            })}
          />
          <FieldIssues field={title} />
        </div>

        <div className="flex min-w-0 flex-col gap-1.5">
          <div className="flex items-center gap-1.5">
            <Label htmlFor={notes.id}>Notes</Label>
            <span className="ms-auto text-caption text-muted-foreground">Markdown</span>
          </div>
          <Textarea
            {...notes.textarea({ rows: 6, maxLength: 50_000, placeholder: "## What’s new\n- …" })}
            className="font-mono"
          />
          <FieldIssues field={notes} />
        </div>

        {wikiBookmarks ? (
          <WikiVersionField
            path={path}
            tag={tag.value}
            bookmarks={wikiBookmarks}
            fields={form.fields.wiki}
            disabled={busy}
            action="Publishing"
          />
        ) : (
          <HiddenFields fields={[form.fields.wiki.kind, form.fields.wiki.name]} />
        )}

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
                      checked={selected.some(samePackage(build))}
                      disabled={busy}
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

        <FieldIssues field={packages} />
        <FormErrors form={form} className="text-caption text-destructive" />
        {deleteError && (
          <p role="alert" className="text-caption text-destructive">
            {deleteError}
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
              disabled={busy}
              status={deleting ? "loading" : undefined}
              onClick={() => void discard()}
            >
              Delete draft
            </Button>
          )}
          <Button
            type="button"
            variant="secondary"
            disabled={busy}
            status={form.pending && !publishing ? "loading" : undefined}
            onClick={() => save(false)}
          >
            Save draft
          </Button>
          <Button type="button" disabled={busy} status={form.pending && publishing ? "loading" : undefined} onClick={() => save(true)}>
            Publish release
          </Button>
        </div>
      </Card>
    </form>
  );
}
