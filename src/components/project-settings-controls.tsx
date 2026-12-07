"use client";

import { useState } from "react";
import { FormErrors, useField, useForm } from "@treatjs/react";
import { changeProjectDeletion, saveProjectSettings, type DangerSettings, type GeneralSettings } from "$/settings";
import { FieldIssues } from "@/components/field-issues";
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle, AlertDialogTrigger } from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { SettingsSection } from "@/components/settings-nav";

const roleItems = { admin: "Admins", maintainer: "Maintainers", contributor: "Contributors" };
const approvalCounts = Array.from({ length: 10 }, (_, i) => String(i + 1));

/** The General and Trunk rules sections: one form, saved together. */
export function GeneralSettingsForm({ path, settings }: { path: string; settings: GeneralSettings }) {
  const [saved, setSaved] = useState(false);
  const form = useForm(saveProjectSettings, {
    initial: {
      path, projectId: settings.id, description: settings.description, defaultBookmark: settings.defaultBookmark,
      role: settings.role, approvals: Math.min(10, Math.max(1, settings.approvals)), requireApprovals: settings.approvals > 0,
      checks: settings.checks, signed: settings.signed, noConflicts: settings.noConflicts, adminPush: settings.adminPush,
    }
  });
  const pathField = useField(form.fields.path);
  const id = useField(form.fields.projectId);
  const description = useField(form.fields.description);
  const bookmark = useField(form.fields.defaultBookmark);
  const role = useField(form.fields.role);
  const approvals = useField(form.fields.approvals);
  const requireApprovals = useField(form.fields.requireApprovals);
  const checks = useField(form.fields.checks);
  const signed = useField(form.fields.signed);
  const noConflicts = useField(form.fields.noConflicts);
  const adminPush = useField(form.fields.adminPush);
  // Maintainers who are not project admins see the trunk values read-only. The hidden inputs
  // carry every value, so a description save leaves the trunk values unchanged.
  const locked = !settings.canEditTrunk;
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
      <input {...pathField.input({ type: "hidden" })} />
      <input {...id.input({ type: "hidden" })} />
      <input {...bookmark.input({ type: "hidden" })} />
      <input {...role.input({ type: "hidden" })} />
      <input {...approvals.input({ type: "hidden" })} />
      {/* Outside the labels, which would otherwise toggle them instead of the visible checkboxes. */}
      {[requireApprovals, checks, signed, noConflicts, adminPush].map((field) => <input key={field.id} {...field.checkbox()} hidden />)}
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
        <p className="text-caption text-muted-foreground">Set the project’s policy for operations that move trunk. Proposal merges follow these rules. A push that moves trunk directly needs “Let admins move trunk directly…” and a project admin, and its new changes must meet the signing and conflict rules.</p>
        {lockedCaption}
      </>}>
        <div className="flex flex-col gap-1.5">
          <div className="flex flex-wrap items-center gap-2 text-label">
            <label htmlFor={`${role.id}-trigger`}>Who can merge into or move trunk</label>
            <Select<string> items={roleItems} value={role.value} onValueChange={change(role)} disabled={locked}>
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
            <Checkbox checked={requireApprovals.value} disabled={locked} aria-label="Require maintainer approval" onCheckedChange={change(requireApprovals)} />
            Require
          </label>
          <Select<string> value={approvals.value} onValueChange={change(approvals)} disabled={locked}>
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
          <label key={field.id} className="flex items-center gap-2.5 text-label has-data-disabled:text-muted-foreground">
            <Checkbox checked={field.value} disabled={locked} onCheckedChange={change(field)} />
            {label}
          </label>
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

/** The Danger zone section: schedule or cancel the project's deletion. */
export function DangerSettingsSection({ path, settings }: { path: string; settings: DangerSettings }) {
  const pending = settings.deleteAt !== null;
  const form = useForm(changeProjectDeletion, { initial: { path, projectId: settings.projectId, confirmation: "", cancel: pending } });
  const pathField = useField(form.fields.path);
  const projectId = useField(form.fields.projectId);
  const confirmation = useField(form.fields.confirmation);
  const cancel = useField(form.fields.cancel);

  return (
    <SettingsSection id="danger-zone" title="Danger zone">
    <div className="flex flex-col items-start justify-between gap-3 rounded-md border border-destructive p-3.5 md:flex-row md:items-center">
      <div>
        <h3 className="font-semibold">Delete permanently</h3>
        {settings.deleteAt ? (
          <p className="text-caption text-muted-foreground">Deletion is scheduled for <time dateTime={settings.deleteAt}>{new Intl.DateTimeFormat("en", { dateStyle: "medium", timeStyle: "short", timeZone: "UTC" }).format(new Date(settings.deleteAt))} UTC</time>.</p>
        ) : (
          <p className="text-caption text-muted-foreground">Deletion waits 7 days, then permanently removes the repository and its project data. Download a backup first.</p>
        )}
      </div>
      {pending ? (
        <form {...form.props}>
          {form.hidden}
          <input {...pathField.input({ type: "hidden" })} />
          <input {...projectId.input({ type: "hidden" })} />
          <input {...confirmation.input({ type: "hidden" })} />
          <input {...cancel.checkbox()} hidden />
          <Button type="submit" variant="secondary" disabled={form.pending}>Cancel deletion</Button>
          <FormErrors form={form} />
        </form>
      ) : (
        <AlertDialog>
          <AlertDialogTrigger render={<Button size="sm" variant="destructive" />}>Delete repository…</AlertDialogTrigger>
          <AlertDialogContent>
            <form {...form.props} className="flex flex-col gap-3.5">
              {form.hidden}
              <input {...pathField.input({ type: "hidden" })} />
              <input {...projectId.input({ type: "hidden" })} />
              <input {...cancel.checkbox()} hidden />
              <AlertDialogHeader>
                <AlertDialogTitle>Schedule permanent deletion</AlertDialogTitle>
                <AlertDialogDescription>The repository, its issues, and its other project data will be removed after 7 days. You can cancel before then.</AlertDialogDescription>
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
    </SettingsSection>
  );
}
