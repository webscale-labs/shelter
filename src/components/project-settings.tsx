import type { ReactNode } from "react";
import type { CollaboratorSettings } from "$/collaborators";
import type { DangerSettings, GeneralSettings, IssueTypeSettings } from "$/settings";
import type { HostingSettings } from "$/sites";
import type { WikiSettings } from "$/settings_wiki";
import { DeploySettingsSection } from "@/components/ci/deploy-settings";
import { LockUpdatesSettingsSection } from "@/components/ci/lock-updates";
import { ReproducibilitySettingsSection } from "@/components/ci/reproducibility-settings";
import { CiRunnersSection } from "@/components/ci/runners-settings";
import { SecretsSettingsSection } from "@/components/ci/secrets-settings";
import { HostingSettingsSection } from "@/components/hosting-settings";
import { CollaboratorsSection } from "@/components/project-collaborators";
import { DangerSettingsSection, GeneralSettingsForm } from "@/components/project-settings-controls";
import { SettingsNav, SettingsSection } from "@/components/settings-nav";
import { WikiSettingsSection } from "@/components/settings-wiki";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { plural } from "@/lib/format";
import { projectHref } from "@/lib/project-route";

const sections = [
  ["general", "General"],
  ["trunk-rules", "Trunk rules"],
  ["collaborators", "Collaborators"],
  ["issue-types", "Issue types"],
  ["wiki", "Wiki"],
  ["lock-updates", "Lockfile updates"],
  ["secrets", "Secrets & inputs"],
  ["deploy", "Deploy & effects"],
  ["hosting", "Hosting"],
  ["reproducibility-scip", "Repro, SCIP & scratch"],
  ["ci-runners", "CI runners"],
  ["danger-zone", "Danger zone"],
] as const;

const unhosted = sections.filter(([id]) => id !== "hosting");

/**
 * The settings page of the project at `path` around `children`: the panel of every section, or
 * the editor of one issue type (`editingIssueType`), which marks Issue types in the nav. `hosting` says
 * whether the project has the Hosting section.
 */
export function ProjectSettings({ path, hosting, editingIssueType = false, children }: {
  path: string;
  hosting: boolean;
  editingIssueType?: boolean;
  children: ReactNode;
}) {
  return (
    <section aria-labelledby="project-settings-title" className="flex min-w-0 flex-col gap-4 md:gap-5">
      <header>
        <h1 id="project-settings-title" className="font-display text-tab">Project settings</h1>
      </header>
      <div className="grid min-w-0 items-start gap-4 md:grid-cols-[11rem_minmax(0,1fr)] lg:grid-cols-[15rem_minmax(0,1fr)] lg:gap-6">
        <SettingsNav label="Project settings sections" base={projectHref(path, "/settings")} sections={hosting ? sections : unhosted}
          inPage={!editingIssueType} active={editingIssueType ? "issue-types" : undefined} />
        <div className="min-w-0">{children}</div>
      </div>
    </section>
  );
}

export function SettingsPanel({ path, general, collaborators, issueTypes, wiki, hosting, danger }: {
  path: string;
  general: GeneralSettings;
  /** `null` for a subproject, which has the people of its project. */
  collaborators: CollaboratorSettings | null;
  issueTypes: IssueTypeSettings;
  /** `null` without a wiki. */
  wiki: WikiSettings | null;
  /** `null` if the project can't have a site. */
  hosting: HostingSettings | null;
  danger: DangerSettings;
}) {
  return (
    // The sections keep what they loaded, which is not that of another project.
    <Card key={path} className="min-w-0 gap-0 divide-y p-0">
      <GeneralSettingsForm key={general.id} path={path} settings={general} />
      {collaborators && <CollaboratorsSection path={path} settings={collaborators} />}
      <IssueTypesSection path={path} settings={issueTypes} />
      <WikiSettingsSection path={path} settings={wiki} />
      <LockUpdatesSettingsSection path={path} />
      <SecretsSettingsSection path={path} initialManualOnly={general.pinUpdatesManualOnly} />
      <DeploySettingsSection path={path} />
      {hosting && <HostingSettingsSection path={path} settings={hosting} />}
      <ReproducibilitySettingsSection path={path} />
      <CiRunnersSection path={path} />
      <DangerSettingsSection key={danger.deleteAt ?? danger.projectId} path={path} settings={danger} />
    </Card>
  );
}

function IssueTypesSection({ path, settings }: { path: string; settings: IssueTypeSettings }) {
  return (
    <SettingsSection id="issue-types" title="Issue types"
      action={<Button size="lg" render={<a href={projectHref(path, "/settings/issue-types/[key]", { key: "new" })} />}>New issue type</Button>}>
      <div className="overflow-hidden rounded-md border">
        <div aria-hidden className="hidden grid-cols-[minmax(0,1fr)_7rem_8rem_3.25rem] gap-3 bg-secondary px-3.5 py-2 text-caption sm:grid">
          <span>Type</span><span>Form fields</span><span>Default labels</span>
        </div>
        <ul className="divide-y border-t max-sm:border-t-0">
          {settings.types.map((item) => (
            <li key={item.key} className="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-3 gap-y-1.5 px-3.5 py-3 sm:grid-cols-[minmax(0,1fr)_7rem_8rem_3.25rem]">
              <div className="min-w-0">
                <p className="break-words text-label font-semibold">{item.name}</p>
                <p className="break-words text-caption text-muted-foreground">{item.description}</p>
              </div>
              <span className="row-start-2 text-caption text-muted-foreground sm:col-start-2 sm:row-start-1 sm:text-label sm:text-foreground">
                {item.fields.length + 1} {plural(item.fields.length + 1, "field")}
              </span>
              <div className="col-start-1 row-start-3 flex flex-wrap gap-1 empty:hidden sm:col-start-3 sm:row-start-1">
                {item.labels.map((label) => <Badge key={label} size="sm" className="max-w-full">{label}</Badge>)}
              </div>
              <Button className="col-start-2 row-start-1 justify-self-end sm:col-start-4" variant="secondary"
                aria-label={`Edit ${item.name}`} render={<a href={projectHref(path, "/settings/issue-types/[key]", { key: item.key })} />}>Edit</Button>
            </li>
          ))}
        </ul>
      </div>
    </SettingsSection>
  );
}
