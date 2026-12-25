"use client";

import { Fragment, useState } from "react";
import { FormErrors, useField, useForm } from "@treatjs/react";
import type { ProjectVisibility } from "$/enums";
import { changeProjectDeletion, changeProjectVisibility, renameProject, saveProjectSettings, type DangerSettings, type GeneralSettings } from "$/settings";
import { FieldIssues } from "@/components/field-issues";
import { HiddenFields } from "@/components/hidden-fields";
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle, AlertDialogTrigger } from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { RadioGroup, RadioGroupItem } from "@/components/ui/radio-group";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { SettingsSection } from "@/components/settings-nav";
import { Time } from "@/components/time";
import { projectHref } from "@/lib/project-route";

const roleItems = { admin: "Admins", maintainer: "Maintainers", contributor: "Contributors" };
const approvalCounts = Array.from({ length: 10 }, (_, i) => String(i + 1));

/** The General and Trunk rules sections: one form, saved together. */
export function GeneralSettingsForm({ path, settings }: { path: string; settings: GeneralSettings }) {
  const [saved, setSaved] = useState(false);
  const form = useForm(saveProjectSettings, {
    initial: {
      path, projectId: settings.id, description: settings.description, defaultBookmark: settings.defaultBookmark,
      role: settings.role, approvals: Math.min(10, Math.max(1, settings.approvals)), requireApprovals: settings.approvals > 0,
      checks: settings.checks, signed: settings.signed, serverSigned: settings.serverSigned, noConflicts: settings.noConflicts, adminPush: settings.adminPush,
    }
  });
  const description = useField(form.fields.description);
  const bookmark = useField(form.fields.defaultBookmark);
  const role = useField(form.fields.role);
  const approvals = useField(form.fields.approvals);
  const requireApprovals = useField(form.fields.requireApprovals);
  const checks = useField(form.fields.checks);
  const signed = useField(form.fields.signed);
  const serverSigned = useField(form.fields.serverSigned);
  const noConflicts = useField(form.fields.noConflicts);
  const adminPush = useField(form.fields.adminPush);
  // Maintainers who are not project admins see the trunk values read-only. The hidden inputs
  // carry every value, so a description save leaves the trunk values unchanged.
  const locked = !settings.canEditTrunk;
  // A subproject has the rules of its parent, for project admins too. Its trunk bookmark is its own.
  const rulesLocked = locked || settings.parent !== null;
  const lockedCaption = locked && <p className="text-caption text-muted-foreground">Only project admins can change trunk rules and the trunk bookmark.</p>;
  const change = <T,>(field: { set: (value: T) => void }) => (value: T | null) => {
    if (value === null) return;
    field.set(value);
    setSaved(false);
  };

  return (
    <form {...form.props} className="flex min-w-0 flex-col divide-y" onChange={() => setSaved(false)}
      onSubmit={(event) => {
        event.preventDefault();
        void form.submit().then((outcome) => setSaved(outcome.type === "success"));
      }}>
      {form.hidden}
      {/* Outside the labels, which would otherwise toggle them instead of the visible checkboxes. */}
      <HiddenFields
        fields={[form.fields.path, form.fields.projectId, form.fields.defaultBookmark, form.fields.role, form.fields.approvals]}
        checks={[form.fields.requireApprovals, form.fields.checks, form.fields.signed, form.fields.serverSigned, form.fields.noConflicts, form.fields.adminPush]}
      />
      <SettingsSection id="general" title="General">
        <label className="flex flex-col gap-1.5 text-caption font-semibold" htmlFor={description.id}>
          Description
          <Input {...description.input({ maxLength: 2048 })} className="font-normal" />
          <FieldIssues field={description} />
        </label>
        <div className="flex flex-col gap-1.5 sm:w-1/2">
          <label className="text-caption font-semibold" htmlFor={`${bookmark.id}-trigger`}>Trunk bookmark</label>
          <Select<string> value={bookmark.value} onValueChange={change(bookmark)} disabled={locked}>
            <SelectTrigger id={`${bookmark.id}-trigger`} className="w-full min-w-0 font-mono">
              <SelectValue />
            </SelectTrigger>
            <SelectContent position="popper">
              {settings.bookmarks.map((name) => <SelectItem key={name} value={name} className="font-mono">{name}</SelectItem>)}
            </SelectContent>
          </Select>
          <FieldIssues field={bookmark} />
        </div>
      </SettingsSection>
      <SettingsSection id="trunk-rules" title="Trunk rules" description={<>
        {settings.parent === null
          ? <p className="text-caption text-muted-foreground">Set the project’s policy for operations that move trunk. Proposal merges follow these rules. A push that moves trunk directly needs “Let admins move trunk directly…” and a project admin, and its new changes must meet the signing and conflict rules.</p>
          : <p className="text-caption text-muted-foreground">The wiki follows the trunk rules of {settings.parent}, but never requires checks. Change them in the <a className="underline" href={`${projectHref(settings.parent, "/settings")}#trunk-rules`}>settings of {settings.parent}</a>.</p>}
        {lockedCaption}
      </>}>
        <div className="flex flex-col gap-1.5">
          <div className="flex flex-wrap items-center gap-2 text-label">
            <label htmlFor={`${role.id}-trigger`}>Who can merge into or move trunk</label>
            <Select<string> items={roleItems} value={role.value} onValueChange={change(role)} disabled={rulesLocked}>
              <SelectTrigger id={`${role.id}-trigger`} fit="widest">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {Object.entries(roleItems).map(([value, label]) => <SelectItem key={value} value={value}>{label}</SelectItem>)}
              </SelectContent>
            </Select>
          </div>
          <p className="text-caption text-muted-foreground">Contributors can push bookmarks and open proposals.</p>
        </div>
        <div className="flex flex-wrap items-center gap-2.5 text-label">
          <label className="flex items-center gap-2.5 has-data-disabled:text-muted-foreground">
            <Checkbox checked={requireApprovals.value} disabled={rulesLocked} aria-label="Require maintainer approval" onCheckedChange={change(requireApprovals)} />
            Require
          </label>
          <Select<string> value={approvals.value} onValueChange={change(approvals)} disabled={rulesLocked}>
            <SelectTrigger aria-label="Required approval count" fit="widest">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {approvalCounts.map((count) => <SelectItem key={count} value={count}>{count}</SelectItem>)}
            </SelectContent>
          </Select>
          <span>maintainer approval on the latest revision</span>
        </div>
        <FieldIssues field={approvals} />
        {([
          [checks, "Require all checks to pass"],
          [signed, "Require every change to be signed"],
          [noConflicts, "Require no conflicts with trunk"],
          [adminPush, "Let admins move trunk directly with shelter push"],
        ] as const).map(([field, label]) => (
          <Fragment key={field.id}>
            <label className="flex items-center gap-2.5 text-label has-data-disabled:text-muted-foreground">
              <Checkbox checked={field.value} disabled={rulesLocked} onCheckedChange={change(field)} />
              {label}
            </label>
            {field === signed && signed.value && (
              <div className="flex flex-col gap-1 pl-7">
                <label className="flex items-center gap-2.5 text-label has-data-disabled:text-muted-foreground">
                  <Checkbox checked={serverSigned.value} disabled={rulesLocked} onCheckedChange={change(serverSigned)} />
                  Accept Shelter’s signature
                </label>
                <p className="text-caption text-muted-foreground">
                  When a merge rebases or squashes signed changes, Shelter signs the result. Without this, only users’ own
                  keys count, and those merges are refused.
                </p>
              </div>
            )}
          </Fragment>
        ))}
        <FormErrors form={form} />
        <div className="flex w-full flex-wrap items-center justify-end gap-3 max-sm:sticky max-sm:bottom-0 max-sm:z-10 max-sm:border-t max-sm:bg-card max-sm:py-3">
          {saved && <p role="status" className="text-caption text-success">Changes saved.</p>}
          <Button type="submit" size="lg" className="max-sm:w-full" disabled={form.pending}>Save changes</Button>
        </div>
      </SettingsSection>
    </form>
  );
}

const VISIBILITIES: Record<ProjectVisibility, { title: string; who: string }> = {
  public: { title: "Public", who: "everyone, also without an account" },
  members: { title: "Members", who: "everyone with an account on this server" },
  private: { title: "Private", who: "the owner, collaborators, and server admins" },
};

const OFFERED_VISIBILITIES = ["public", "members", "private"] as const;

function Visibility({ path, projectId, visibility }: { path: string; projectId: string; visibility: ProjectVisibility }) {
  const form = useForm(changeProjectVisibility, { initial: { path, projectId, visibility } });
  const chosen = useField(form.fields.visibility);

  return (
    <div className="flex flex-col items-start justify-between gap-3 rounded-md border border-destructive p-3.5 md:flex-row md:items-center">
      <div>
        <h3 className="font-semibold">Visibility: {VISIBILITIES[visibility].title}</h3>
        <p className="text-caption text-muted-foreground">Can be seen by {VISIBILITIES[visibility].who}.</p>
      </div>
      <AlertDialog>
        <AlertDialogTrigger render={<Button size="sm" variant="secondary" />}>Change visibility…</AlertDialogTrigger>
        <AlertDialogContent>
          <form {...form.props} className="flex flex-col gap-3.5">
            {form.hidden}
            <HiddenFields fields={[form.fields.path, form.fields.projectId, form.fields.visibility]} />
            <AlertDialogHeader>
              <AlertDialogTitle>Change visibility</AlertDialogTitle>
              <AlertDialogDescription>
                This covers the code, issues, proposals, releases, and wiki of <code className="font-mono break-all">{path}</code>. Clones that people already have stay with them.
              </AlertDialogDescription>
            </AlertDialogHeader>
            <RadioGroup aria-label="Visibility" value={chosen.value} disabled={form.pending} className="gap-2.5"
              onValueChange={(value) => {
                const picked = OFFERED_VISIBILITIES.find((option) => option === value);
                if (picked) chosen.set(picked);
              }}>
              {OFFERED_VISIBILITIES.map((value) => (
                <label key={value} className="flex cursor-pointer items-start gap-2.5">
                  <RadioGroupItem value={value} className="mt-0.5" />
                  <span className="grid"><span className="font-bold">{VISIBILITIES[value].title}</span><span className="text-caption text-muted-foreground">Can be seen by {VISIBILITIES[value].who}.</span></span>
                </label>
              ))}
            </RadioGroup>
            {chosen.value === "public" && visibility !== "public" && (
              <p className="text-caption text-muted-foreground">
                All commits become public with the names and email addresses of their authors, also those of closed proposals.
              </p>
            )}
            <FieldIssues field={chosen} />
            <FormErrors form={form} />
            <AlertDialogFooter>
              <AlertDialogCancel disabled={form.pending}>Cancel</AlertDialogCancel>
              <AlertDialogAction type="submit" variant="primary" disabled={form.pending || chosen.value === visibility}>Change visibility</AlertDialogAction>
            </AlertDialogFooter>
          </form>
        </AlertDialogContent>
      </AlertDialog>
    </div>
  );
}

function RenameProject({ path, projectId, wiki }: { path: string; projectId: string; wiki: string | null }) {
  const [owner = "", current = ""] = path.split("/");
  const form = useForm(renameProject, { initial: { path, projectId, name: current } });
  const name = useField(form.fields.name);
  const next = name.value.trim();

  return (
    <div className="flex flex-col items-start justify-between gap-3 rounded-md border border-destructive p-3.5 md:flex-row md:items-center">
      <div>
        <h3 className="font-semibold">Rename</h3>
        <p className="text-caption text-muted-foreground">Issues, proposals, and history stay. Links and clone URLs with the old name stop working.</p>
      </div>
      <AlertDialog>
        <AlertDialogTrigger render={<Button size="sm" variant="secondary" />}>Rename…</AlertDialogTrigger>
        <AlertDialogContent>
          <form {...form.props} className="flex flex-col gap-3.5">
            {form.hidden}
            <HiddenFields fields={[form.fields.path, form.fields.projectId]} />
            <AlertDialogHeader>
              <AlertDialogTitle>Rename project</AlertDialogTitle>
              <AlertDialogDescription>
                Links to <code className="font-mono break-all">{path}</code> stop working, and each clone needs its remote changed to the new URL. The old name becomes free for a new project.
                {wiki !== null && " The wiki moves along, so its clones need the new URL too."}
              </AlertDialogDescription>
            </AlertDialogHeader>
            <label htmlFor={name.id} className="flex flex-col gap-1.5 text-caption">
              <span>New name</span>
              <Input {...name.input({ autoComplete: "off", autoCapitalize: "none", spellCheck: false })} className="font-mono" />
              <FieldIssues field={name} />
            </label>
            <p className="text-caption text-muted-foreground">
              New path: <code className="font-mono break-all">{owner}/{next || "name"}</code>
              {wiki !== null && <>, wiki: <code className="font-mono break-all">{owner}/{next || "name"}+wiki</code></>}
            </p>
            <FormErrors form={form} />
            <AlertDialogFooter>
              <AlertDialogCancel disabled={form.pending}>Cancel</AlertDialogCancel>
              <AlertDialogAction type="submit" variant="primary" disabled={form.pending || next === "" || next === current}>Rename</AlertDialogAction>
            </AlertDialogFooter>
          </form>
        </AlertDialogContent>
      </AlertDialog>
    </div>
  );
}

/** The Danger zone section: change who sees the project, rename it, and schedule or cancel its deletion. */
export function DangerSettingsSection({ path, settings }: { path: string; settings: DangerSettings }) {
  return (
    <SettingsSection id="danger-zone" title="Danger zone">
    {/* The keys close the dialogs when a change lands on this page again. */}
    {settings.canChangeVisibility && <Visibility key={settings.visibility} path={path} projectId={settings.projectId} visibility={settings.visibility} />}
    {settings.canRename && <RenameProject key={path} path={path} projectId={settings.projectId} wiki={settings.wiki} />}
    <DeletionControls path={path} projectId={settings.projectId} deleteAt={settings.deleteAt} title="Delete permanently" trigger="Delete repository…"
      scope={settings.wiki === null ? "the repository, its issues, and its other project data" : "the repository, its issues, its wiki, and its other project data"} />
    </SettingsSection>
  );
}

/**
 * Schedules the deletion of the repository at `path`, or shows and cancels the scheduled one.
 * `scope` is what goes, in the middle of a sentence. Key it by `deleteAt`, which the form starts from.
 */
export function DeletionControls({ path, projectId, deleteAt, title, trigger, scope }: {
  path: string;
  projectId: string;
  deleteAt: string | null;
  title: string;
  trigger: string;
  scope: string;
}) {
  const pending = deleteAt !== null;
  // The settings page has this form for the project and for its wiki.
  const form = useForm(changeProjectDeletion, { key: projectId, initial: { path, projectId, confirmation: "", cancel: pending } });
  const confirmation = useField(form.fields.confirmation);

  return (
    <div className="flex flex-col items-start justify-between gap-3 rounded-md border border-destructive p-3.5 md:flex-row md:items-center">
      <div>
        <h3 className="font-semibold">{title}</h3>
        {deleteAt ? (
          <p className="text-caption text-muted-foreground">Deletion is scheduled for <Time value={deleteAt} format="dateTime" />. It removes {scope}.</p>
        ) : (
          <p className="text-caption text-muted-foreground">Deletion waits 7 days, then permanently removes {scope}. Download a backup first.</p>
        )}
      </div>
      {pending ? (
        <form {...form.props}>
          {form.hidden}
          <HiddenFields fields={[form.fields.path, form.fields.projectId, form.fields.confirmation]} checks={[form.fields.cancel]} />
          <Button type="submit" variant="secondary" disabled={form.pending}>Cancel deletion</Button>
          <FormErrors form={form} />
        </form>
      ) : (
        <AlertDialog>
          <AlertDialogTrigger render={<Button size="sm" variant="destructive" />}>{trigger}</AlertDialogTrigger>
          <AlertDialogContent>
            <form {...form.props} className="flex flex-col gap-3.5">
              {form.hidden}
              <HiddenFields fields={[form.fields.path, form.fields.projectId]} checks={[form.fields.cancel]} />
              <AlertDialogHeader>
                <AlertDialogTitle>Schedule permanent deletion</AlertDialogTitle>
                <AlertDialogDescription>This removes {scope} after 7 days. You can cancel before then.</AlertDialogDescription>
              </AlertDialogHeader>
              <label htmlFor={confirmation.id} className="flex flex-col gap-1.5 text-caption">
                <span>Type <code className="font-mono">{path}</code> to confirm.</span>
                <Input {...confirmation.input({ autoComplete: "off", spellCheck: false })} />
                <FieldIssues field={confirmation} />
              </label>
              <FormErrors form={form} />
              <AlertDialogFooter>
                <AlertDialogCancel disabled={form.pending}>Cancel</AlertDialogCancel>
                <AlertDialogAction type="submit" disabled={form.pending || confirmation.value !== path}>Schedule deletion</AlertDialogAction>
              </AlertDialogFooter>
            </form>
          </AlertDialogContent>
        </AlertDialog>
      )}
    </div>
  );
}
