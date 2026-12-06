"use client";

import { useState } from "react";
import { FormErrors, useField, useForm } from "@treatjs/vite/forms";
import { changeProjectDeletion, saveProjectSettings, type DangerSettings, type GeneralSettings } from "$/settings";
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle, AlertDialogTrigger } from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Input } from "@/components/ui/input";

const selectClass = "h-8 max-w-full rounded-sm border border-input bg-background px-2.5 text-label focus-ring";

export function GeneralSettingsForm({ path, settings, trunkOnly }: { path: string; settings: GeneralSettings; trunkOnly: boolean }) {
  const [saved, setSaved] = useState(false);
  const form = useForm(saveProjectSettings, {
    initial: {
      path, projectId: settings.id, trunkOnly, description: settings.description, defaultBookmark: settings.defaultBookmark,
      role: settings.role, approvals: Math.min(10, Math.max(1, settings.approvals)), requireApprovals: settings.approvals > 0,
      checks: settings.checks, signed: settings.signed, noConflicts: settings.noConflicts, adminPush: settings.adminPush,
    }
  });
  const pathField = useField(form.fields.path);
  const id = useField(form.fields.projectId);
  const trunk = useField(form.fields.trunkOnly);
  const description = useField(form.fields.description);
  const bookmark = useField(form.fields.defaultBookmark);
  const role = useField(form.fields.role);
  const approvals = useField(form.fields.approvals);
  const requireApprovals = useField(form.fields.requireApprovals);
  const checks = useField(form.fields.checks);
  const signed = useField(form.fields.signed);
  const noConflicts = useField(form.fields.noConflicts);
  const adminPush = useField(form.fields.adminPush);
  // Maintainers who are not project admins see the trunk values read-only; hidden inputs still
  // submit the stored values, so a description save leaves them unchanged.
  const locked = !settings.canEditTrunk;
  const lockedCaption = locked && <p className="text-caption text-muted-foreground">Only project admins can change trunk rules and the trunk bookmark.</p>;

  return (
    <form {...form.props} className="flex min-w-0 flex-col gap-4" onChange={() => setSaved(false)}
      onSubmit={(event) => {
        event.preventDefault();
        void form.submit().then((outcome) => setSaved(outcome.type === "success"));
      }}>
      {form.hidden}
      <input {...pathField.input({ type: "hidden" })} />
      <input {...id.input({ type: "hidden" })} />
      <input {...trunk.checkbox()} hidden />
      {trunkOnly ? <><input {...description.input({ type: "hidden" })} /><input {...bookmark.input({ type: "hidden" })} /></> : (
        <Card className="gap-3.5 p-4 lg:p-[18px]">
          <h2 className="font-semibold">General</h2>
          <label className="flex flex-col gap-1.5 text-caption font-semibold" htmlFor={description.id}>
            Description
            <Input {...description.input({ maxLength: 2048 })} className="font-normal" />
          </label>
          {locked ? (
            <div className="flex flex-col gap-1.5 text-caption font-semibold sm:w-1/2">
              Trunk bookmark
              <input {...bookmark.input({ type: "hidden" })} />
              <select aria-label="Trunk bookmark" disabled value={bookmark.value} className={`${selectClass} w-full font-mono font-normal`}>
                <option>{bookmark.value}</option>
              </select>
            </div>
          ) : (
            <label className="flex flex-col gap-1.5 text-caption font-semibold sm:w-1/2" htmlFor={bookmark.id}>
              Trunk bookmark
              <select {...bookmark.select({ className: `${selectClass} w-full font-mono font-normal` })}>
                {settings.bookmarks.map((name) => <option key={name}>{name}</option>)}
              </select>
            </label>
          )}
        </Card>
      )}
      <Card className="gap-3.5 p-4 lg:p-[18px]">
        <div>
          <h2 className="font-semibold">Trunk rules</h2>
          <p className="text-caption text-muted-foreground">Set the project’s policy for operations that move trunk. Proposal merges follow these rules. A push that moves trunk directly needs “Let admins move trunk directly…” and a project admin, and its new changes must meet the signing and conflict rules.</p>
          {lockedCaption}
        </div>
        {locked && <>
          <input {...role.input({ type: "hidden" })} />
          <input {...approvals.input({ type: "hidden" })} />
          {[requireApprovals, checks, signed, noConflicts, adminPush].map((field) => <input key={field.id} {...field.checkbox()} hidden />)}
        </>}
        <div className="flex flex-col gap-1.5">
          <label className="flex flex-wrap items-center gap-2 text-label" htmlFor={locked ? undefined : role.id}>
            Who can merge into or move trunk
            <select {...(locked ? { disabled: true, value: role.value, "aria-label": "Who can merge into or move trunk", className: selectClass } : role.select({ className: selectClass }))}>
              <option value="admin">Admins</option>
              <option value="maintainer">Maintainers</option>
              <option value="contributor">Contributors</option>
            </select>
          </label>
          <p className="text-caption text-muted-foreground">Contributors can push bookmarks and open proposals.</p>
        </div>
        <div className="flex flex-wrap items-center gap-2.5 text-label">
          <label className="flex items-center gap-2.5">
            <input {...(locked
              ? { type: "checkbox", disabled: true, checked: requireApprovals.value, "aria-label": "Require maintainer approval", className: "size-4 accent-primary" }
              : requireApprovals.checkbox({ "aria-label": "Require maintainer approval", className: "size-4 accent-primary" }))} />
            Require
          </label>
          <select {...(locked
            ? { disabled: true, value: approvals.value, "aria-label": "Required approval count", className: selectClass }
            : approvals.select({ "aria-label": "Required approval count", className: selectClass }))}>
            {Array.from({ length: 10 }, (_, i) => <option key={i + 1} value={i + 1}>{i + 1}</option>)}
          </select>
          <span>maintainer approval on the latest revision</span>
        </div>
        {([
          [checks, "Require all checks to pass"],
          [signed, "Require every change to be signed"],
          [noConflicts, "Require no conflicts with trunk"],
          [adminPush, "Let admins move trunk directly with shelter push"],
        ] as const).map(([field, label]) => (
          <label key={field.id} className="flex items-center gap-2.5 text-label">
            <input {...(locked
              ? { type: "checkbox", disabled: true, checked: field.value, className: "size-4 accent-primary" }
              : field.checkbox({ className: "size-4 accent-primary" }))} />
            {label}
          </label>
        ))}
      </Card>
      <FormErrors form={form} />
      <div className="flex w-full flex-wrap items-center justify-end gap-3 max-sm:sticky max-sm:bottom-0 max-sm:z-10 max-sm:border-t max-sm:bg-background max-sm:py-3">
        {saved && <p role="status" className="text-caption text-success">Changes saved.</p>}
        <Button type="submit" size="lg" className="max-sm:w-full" disabled={form.pending}>Save changes</Button>
      </div>
    </form>
  );
}

export function DangerSettingsCard({ path, settings }: { path: string; settings: DangerSettings }) {
  const pending = settings.deleteAt !== null;
  const form = useForm(changeProjectDeletion, { initial: { path, projectId: settings.projectId, confirmation: "", cancel: pending } });
  const pathField = useField(form.fields.path);
  const projectId = useField(form.fields.projectId);
  const confirmation = useField(form.fields.confirmation);
  const cancel = useField(form.fields.cancel);

  return (
    <Card className="flex flex-col items-start justify-between gap-3 border-destructive p-4 md:flex-row md:items-center lg:p-[18px]">
      <div>
        <h2 className="font-semibold">Delete permanently</h2>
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
    </Card>
  );
}
