"use client";

import { useState } from "react";
import { FormErrors, useField, useForm } from "@treatjs/react";
import { saveWikiSettings, type WikiSettings } from "$/settings_wiki";

import { FieldIssues } from "@/components/field-issues";
import { HiddenFields } from "@/components/hidden-fields";
import { DeletionControls } from "@/components/project-settings-controls";
import { SettingsSection } from "@/components/settings-nav";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { projectHref } from "@/lib/project-route";

/** The Wiki section of the settings of the project at `path`: what the wiki has of its own. */
export function WikiSettingsSection({ path, settings }: { path: string; settings: WikiSettings | null }) {
  if (settings === null) {
    return (
      <SettingsSection
        id="wiki"
        title="Wiki"
        description={<p className="text-caption text-muted-foreground">This project has no wiki.</p>}
        action={<Button variant="secondary" render={<a href={projectHref(path, "/wiki")} />}>Set up wiki…</Button>}
      >
        {null}
      </SettingsSection>
    );
  }
  return (
    <SettingsSection
      id="wiki"
      title="Wiki"
      description={
        <p className="text-caption text-muted-foreground">
          The wiki is the repository <code className="font-mono break-all">{settings.path}</code>. It has the visibility, the
          people, and the trunk rules of this project, but never requires checks.
        </p>
      }
    >
      <WikiForm key={settings.projectId} path={path} settings={settings} />
      <DeletionControls
        key={`${settings.projectId}:${settings.deleteAt}`}
        path={settings.path}
        projectId={settings.projectId}
        deleteAt={settings.deleteAt}
        title="Delete the wiki"
        trigger="Delete wiki…"
        scope="the wiki, its proposals, and the wiki versions of all releases"
      />
    </SettingsSection>
  );
}

function WikiForm({ path, settings }: { path: string; settings: WikiSettings }) {
  const [saved, setSaved] = useState(false);
  const form = useForm(saveWikiSettings, {
    initial: {
      path,
      projectId: settings.projectId,
      opened: settings.opened,
      description: settings.description,
      defaultBookmark: settings.defaultBookmark,
    },
  });
  const description = useField(form.fields.description);
  const bookmark = useField(form.fields.defaultBookmark);

  return (
    <form
      {...form.props}
      className="flex min-w-0 flex-col gap-3.5"
      onChange={() => setSaved(false)}
      onSubmit={(event) => {
        event.preventDefault();
        void form.submit().then((outcome) => setSaved(outcome.type === "success"));
      }}
    >
      {form.hidden}
      <HiddenFields fields={[form.fields.path, form.fields.projectId, form.fields.opened, form.fields.defaultBookmark]} />
      <label className="flex flex-col gap-1.5 text-caption font-semibold" htmlFor={description.id}>
        Description of the wiki
        <Input {...description.input({ maxLength: 2048 })} className="font-normal" />
        <FieldIssues field={description} />
      </label>
      <div className="flex flex-col gap-1.5 sm:w-1/2">
        <label className="text-caption font-semibold" htmlFor={`${bookmark.id}-trigger`}>Trunk bookmark of the wiki</label>
        <Select<string>
          value={bookmark.value}
          disabled={!settings.canEditTrunk}
          onValueChange={(value) => {
            if (value === null) return;
            bookmark.set(value);
            setSaved(false);
          }}
        >
          <SelectTrigger id={`${bookmark.id}-trigger`} className="w-full min-w-0 font-mono">
            <SelectValue />
          </SelectTrigger>
          <SelectContent position="popper">
            {settings.bookmarks.map((name) => <SelectItem key={name} value={name} className="font-mono">{name}</SelectItem>)}
          </SelectContent>
        </Select>
        {!settings.canEditTrunk && (
          <p className="text-caption text-muted-foreground">Only project admins can change the trunk bookmark.</p>
        )}
        <FieldIssues field={bookmark} />
      </div>
      <FormErrors form={form} className="text-caption text-destructive" />
      <div className="flex w-full flex-wrap items-center justify-end gap-3">
        {saved && <p role="status" className="text-caption text-success">Changes saved.</p>}
        <Button type="submit" size="lg" variant="secondary" className="max-sm:w-full" disabled={form.pending}>Save wiki settings</Button>
      </div>
    </form>
  );
}
