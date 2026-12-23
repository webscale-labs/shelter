"use client";

import * as React from "react";
import { FormErrors, type ValueFields, useField, useForm } from "@treatjs/react";
import type { WikiVersion, WikiVersionKind } from "$/release_pins";
import { type WikiPreview, previewReleaseWiki, saveReleaseWiki } from "$/releases";
import { FieldIssues } from "@/components/field-issues";
import { HiddenFields } from "@/components/hidden-fields";
import { errorMessage } from "@/components/problem";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { RadioGroup, RadioGroupItem } from "@/components/ui/radio-group";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { firstLine, shortId } from "@/lib/format";
import { commitRev } from "@/lib/project-route";
import { cn } from "@/lib/utils";

const KINDS: Record<WikiVersionKind, string> = {
  tag: "Bookmark with the tag’s name",
  bookmark: "Another bookmark",
  change: "Fixed change",
  none: "No wiki version",
};

/** How long typing rests before the version is looked up. */
const LOOKUP_DELAY = 200;

type Lookup = { key: string; preview: WikiPreview | null; problem: string | null };

/** What the release `tag` would show with this version, looked up as it changes. */
function useLookup(path: string, tag: string, kind: WikiVersionKind, name: string): { lookup: Lookup | null; current: boolean } {
  const [lookup, setLookup] = React.useState<Lookup | null>(null);
  const needsName = kind === "bookmark" || kind === "change";
  const ready = kind !== "none" && (needsName ? name : tag) !== "";
  const key = JSON.stringify([tag, kind, name]);
  React.useEffect(() => {
    if (!ready) return;
    let cancelled = false;
    const found = (result: Omit<Lookup, "key">) => {
      if (!cancelled) setLookup({ key, ...result });
    };
    const timer = setTimeout(() => {
      previewReleaseWiki(path, tag, { kind, name: needsName ? name : null }).then(
        (preview) => found({ preview, problem: null }),
        (error: unknown) => found({ preview: null, problem: errorMessage(error) }),
      );
    }, LOOKUP_DELAY);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [path, key, ready]);
  return { lookup: ready ? lookup : null, current: lookup?.key === key };
}

/** What the version means before it is looked up. */
const MEANINGS: Record<WikiVersionKind, string> = {
  tag: "Starts at the wiki’s trunk, unless the wiki has the bookmark already.",
  bookmark: "The release follows the bookmark, so its docs can still be corrected.",
  change: "A change ID, or another revision that names one change. Later edits of the wiki don’t show.",
  none: "Readers of this release find no docs. You can choose a version at any time.",
};

function Meaning({ kind, preview, action }: { kind: WikiVersionKind; preview: WikiPreview | null; action: string }) {
  if (preview === null) return "The wiki has no pages yet, so this release gets no version. You can choose one later.";
  const at = (
    <>
      <span className="font-mono text-foreground">{shortId(preview.commit.changeId)}</span> · {firstLine(preview.commit)}
    </>
  );
  const name = <span className="font-mono text-foreground">{preview.bookmark}</span>;
  if (kind === "change") return <>Always shows {at}</>;
  if (preview.creates) return <>{action} creates {name} in the wiki at {at}</>;
  return <>Follows {name}, which is at {at}</>;
}

/**
 * The choice between the two commits of a fixed change that was rewritten since the release got it.
 * The change ID keeps the commit that the release shows, and the ID of the current one replaces it.
 */
function RewrittenCommits({
  rewritten: { pinned, current },
  value,
  disabled,
  onChange,
}: {
  rewritten: NonNullable<WikiPreview["rewritten"]>;
  value: string;
  disabled: boolean;
  onChange: (revision: string) => void;
}) {
  const update = commitRev(current.commitId);
  const options = [
    { value: pinned.changeId, label: "Keep", commit: pinned },
    { value: update, label: "Update to", commit: current },
  ];
  return (
    <div className="grid min-w-0 gap-2 rounded-md border bg-secondary p-3">
      <p className="text-caption">This change was rewritten after the release got it.</p>
      <RadioGroup
        aria-label="Commit of the change"
        value={value === update ? update : pinned.changeId}
        disabled={disabled}
        className="gap-2"
        onValueChange={onChange}
      >
        {options.map((option) => (
          <label key={option.value} className="flex min-w-0 cursor-pointer items-start gap-2.5 text-caption">
            <RadioGroupItem value={option.value} className="mt-0.5" />
            <span className="min-w-0 break-words">
              {option.label} <span className="font-mono">{shortId(option.commit.commitId)}</span>
              <span className="text-muted-foreground"> · {firstLine(option.commit)}</span>
            </span>
          </label>
        ))}
      </RadioGroup>
    </div>
  );
}

/**
 * The version of the wiki that the release `tag` shows: its kind, the bookmark or change that the
 * kind needs, and what readers would see. `action` is what stores it, as the start of a sentence.
 */
export function WikiVersionField({
  path,
  tag,
  bookmarks,
  fields,
  disabled,
  action,
}: {
  path: string;
  tag: string;
  bookmarks: string[];
  fields: ValueFields<WikiVersion>;
  disabled: boolean;
  action: string;
}) {
  const kind = useField(fields.kind);
  const name = useField(fields.name);
  const chosen = (kind.value || "tag") as WikiVersionKind;
  const { lookup, current } = useLookup(path, tag.trim(), chosen, name.value.trim());
  const preview = lookup?.preview ?? null;
  const hint = `${name.id}-hint`;

  // An issue about the tag's own bookmark sits at `name`, so a new tag has to clear it.
  React.useEffect(() => {
    if (name.issues.length > 0) name.set(name.value);
  }, [tag]);

  // A draft can name a bookmark that the wiki doesn't have any more.
  const names = name.value !== "" && !bookmarks.includes(name.value) ? [name.value, ...bookmarks] : bookmarks;
  return (
    <div className="flex min-w-0 flex-col gap-1.5">
      <HiddenFields fields={chosen === "change" ? [fields.kind] : [fields.kind, fields.name]} />
      <Label htmlFor={`${kind.id}-trigger`}>Wiki version</Label>
      <div className="flex min-w-0 flex-col gap-2 sm:flex-row">
        <Select<string>
          items={KINDS}
          value={chosen}
          disabled={disabled}
          onValueChange={(next) => {
            if (next === null || next === chosen) return;
            kind.set(next);
            name.set("");
          }}
        >
          <SelectTrigger id={`${kind.id}-trigger`} fit="widest" aria-describedby={hint} className="shrink-0 max-sm:w-full">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {Object.entries(KINDS).map(([value, label]) => (
              <SelectItem key={value} value={value}>{label}</SelectItem>
            ))}
          </SelectContent>
        </Select>
        {chosen === "bookmark" && (
          <Select<string> value={name.value || null} disabled={disabled || names.length === 0} onValueChange={(next) => name.set(next ?? "")}>
            <SelectTrigger aria-label="Bookmark of the wiki" aria-describedby={hint} className="w-full min-w-0 sm:flex-1">
              <SelectValue placeholder={names.length === 0 ? "The wiki has no bookmarks" : "Choose a bookmark"} className="font-mono" />
            </SelectTrigger>
            <SelectContent position="popper">
              {names.map((item) => (
                <SelectItem key={item} value={item} className="font-mono">{item}</SelectItem>
              ))}
            </SelectContent>
          </Select>
        )}
        {chosen === "change" && (
          <Input
            {...name.input({
              placeholder: "trunk()",
              "aria-label": "Change of the wiki",
              "aria-describedby": hint,
              autoComplete: "off",
              autoCapitalize: "none",
              spellCheck: false,
              disabled,
            })}
            className="min-w-0 font-mono sm:flex-1"
          />
        )}
      </div>
      <div id={hint} aria-live="polite" className="min-w-0">
        {name.issues.length > 0 ? (
          <FieldIssues field={name} />
        ) : (
          <p
            className={cn(
              "text-caption break-words text-muted-foreground transition-opacity duration-fast ease-out",
              lookup && !current && "opacity-60",
              lookup?.problem && "text-destructive",
            )}
          >
            {lookup === null ? MEANINGS[chosen] : (lookup.problem ?? <Meaning kind={chosen} preview={lookup.preview} action={action} />)}
          </p>
        )}
        {preview?.unreviewed && (
          <p className="mt-1 text-caption text-warning-text">
            This commit has changes that didn’t come from the wiki’s trunk or a merged proposal, so they may not have been reviewed.
          </p>
        )}
      </div>
      {chosen === "change" && preview?.rewritten && (
        <RewrittenCommits rewritten={preview.rewritten} value={name.value} disabled={disabled} onChange={name.set} />
      )}
    </div>
  );
}

/** The button of a published release that changes the wiki version it shows. */
export function ChangeWikiVersion({
  path,
  tag,
  wiki,
  bookmarks,
}: {
  path: string;
  tag: string;
  wiki: WikiVersion | null;
  bookmarks: string[];
}) {
  const [open, setOpen] = React.useState(false);
  const [saving, setSaving] = React.useState(false);
  return (
    <Dialog open={open} onOpenChange={(next) => { if (!saving) setOpen(next); }}>
      <DialogTrigger
        render={<Button size="sm" variant="secondary" aria-label={`${wiki ? "Change" : "Choose"} the wiki version of ${tag}`} />}
      >
        {wiki ? "Change" : "Choose a version"}
      </DialogTrigger>
      <DialogContent className="sm:max-w-[520px]">
        <WikiVersionForm
          path={path}
          tag={tag}
          // The release's own bookmark is the kind `tag`, however it was chosen.
          wiki={wiki === null || wiki.name === tag && wiki.kind === "bookmark" ? { kind: "tag", name: null } : wiki}
          bookmarks={bookmarks}
          onSaving={setSaving}
          onSaved={() => setOpen(false)}
        />
      </DialogContent>
    </Dialog>
  );
}

function WikiVersionForm({
  path,
  tag,
  wiki,
  bookmarks,
  onSaving,
  onSaved,
}: {
  path: string;
  tag: string;
  wiki: WikiVersion;
  bookmarks: string[];
  onSaving: (saving: boolean) => void;
  onSaved: () => void;
}) {
  const form = useForm(saveReleaseWiki, { initial: { path, tag, wiki } });

  async function save() {
    onSaving(true);
    const outcome = await form.submit();
    onSaving(false);
    if (outcome.type === "success") onSaved();
  }

  return (
    <form
      {...form.props}
      onSubmit={(event) => {
        event.preventDefault();
        void save();
      }}
      className="flex min-w-0 flex-col gap-3.5"
    >
      {form.hidden}
      <HiddenFields fields={[form.fields.path, form.fields.tag]} />
      <DialogHeader>
        <DialogTitle>Wiki version of {tag}</DialogTitle>
        <DialogDescription>
          What readers of this release see as its docs. While a release follows a bookmark, only project admins push to it
          directly, and nobody can delete it.
        </DialogDescription>
      </DialogHeader>
      <WikiVersionField
        path={path}
        tag={tag}
        bookmarks={bookmarks}
        fields={form.fields.wiki}
        disabled={form.pending}
        action="Saving"
      />
      <FormErrors form={form} className="text-caption text-destructive" />
      <DialogFooter>
        <DialogClose render={<Button type="button" variant="secondary" disabled={form.pending} />}>Cancel</DialogClose>
        <Button type="submit" disabled={form.pending} status={form.pending ? "loading" : undefined}>
          Save
        </Button>
      </DialogFooter>
    </form>
  );
}
