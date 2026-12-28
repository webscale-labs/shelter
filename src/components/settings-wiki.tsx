"use client";

import { useState } from "react";
import { FormErrors, useField, useForm } from "@treatjs/react";
import { saveWikiSettings, type WikiSettings } from "$/settings_wiki";

import { ActionForm } from "@/components/action-form";
import { DeletionControls, TrunkBookmark } from "@/components/project-settings-controls";
import { SettingsSection } from "@/components/settings-nav";
import { TextFormField } from "@/components/text-field";
import { Button } from "@/components/ui/button";
import { projectHref } from "@/lib/project-route";

/** The Wiki section of the settings of the project at `path`: what the wiki has of its own. */
export function WikiSettingsSection({ path, settings }: { path: string; settings: WikiSettings | null }) {
  if (settings === null) {
    return (
      <SettingsSection
        id="wiki"
        title="Wiki"
        description="This project has no wiki."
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
      description={<>
        The wiki is the repository <code className="font-mono break-all">{settings.path}</code>. It has the visibility, the
        people, and the trunk rules of this project, but never requires checks.
      </>}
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
    <ActionForm
      form={form}
      fields={[form.fields.path, form.fields.projectId, form.fields.opened, form.fields.defaultBookmark]}
      className="flex min-w-0 flex-col gap-3.5"
      onChange={() => setSaved(false)}
      onOutcome={(outcome) => setSaved(outcome.type === "success")}
    >
      <TextFormField field={description} label="Description of the wiki" maxLength={2048} />
      <TrunkBookmark
        field={bookmark}
        label="Trunk bookmark of the wiki"
        bookmarks={settings.bookmarks}
        locked={!settings.canEditTrunk}
        onPick={() => setSaved(false)}
      >
        {!settings.canEditTrunk && (
          <p className="text-caption text-muted-foreground">Only project admins can change the trunk bookmark.</p>
        )}
      </TrunkBookmark>
      <FormErrors form={form} className="text-caption text-destructive" />
      <div className="flex w-full flex-wrap items-center justify-end gap-3">
        {saved && <p role="status" className="text-caption text-success">Changes saved.</p>}
        <Button type="submit" size="lg" variant="secondary" className="max-sm:w-full" disabled={form.pending}>Save wiki settings</Button>
      </div>
    </ActionForm>
  );
}
