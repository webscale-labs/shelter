import { dangerSettings, generalSettings, issueTypeSettings, type IssueTypeSettings } from "$/settings";
import { DangerSettingsSection, GeneralSettingsForm } from "@/components/project-settings-controls";
import { SettingsNav, SettingsSection } from "@/components/settings-nav";
import { IssueTypeEditor } from "@/components/project-settings-issue-type";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { projectHref } from "@/lib/project-route";

const sections = [
  ["general", "General"],
  ["trunk-rules", "Trunk rules"],
  ["issue-types", "Issue types"],
  ["danger-zone", "Danger zone"],
] as const;

/**
 * The settings of the project at `path`: every section in one panel, or the editor of
 * `issueType` (an issue type's key, or `new`) when given.
 */
export async function ProjectSettings({ path, issueType, notFound }: {
  path: string;
  issueType?: string;
  notFound: () => React.ReactNode;
}) {
  const base = projectHref(path, "/settings");
  let content: React.ReactNode;
  if (issueType) {
    const settings = await issueTypeSettings(path);
    if (!settings) return notFound();
    const template = settings.types.find((item) => item.key === issueType);
    if (!template && issueType !== "new") return notFound();
    content = <IssueTypeEditor key={`${settings.projectId}:${issueType}`} path={path} projectId={settings.projectId}
      template={template} availableLabels={[...new Set([...settings.labels, ...settings.types.flatMap((item) => item.labels)])].sort()} />;
  } else {
    const [general, issueTypes, danger] = await Promise.all([generalSettings(path), issueTypeSettings(path), dangerSettings(path)]);
    if (!general || !issueTypes || !danger) return notFound();
    content = (
      <Card className="min-w-0 gap-0 divide-y p-0">
        <GeneralSettingsForm key={general.id} path={path} settings={general} />
        <IssueTypesSection path={path} settings={issueTypes} />
        <DangerSettingsSection key={danger.deleteAt ?? danger.projectId} path={path} settings={danger} />
      </Card>
    );
  }
  return (
    <section aria-labelledby="project-settings-title" className="flex min-w-0 flex-col gap-4 md:gap-5">
      <header>
        <h1 id="project-settings-title" className="font-display text-tab">Project settings</h1>
      </header>
      <div className="grid min-w-0 items-start gap-4 md:grid-cols-[11rem_minmax(0,1fr)] lg:grid-cols-[15rem_minmax(0,1fr)] lg:gap-6">
        <SettingsNav label="Project settings sections" base={base} sections={sections} inPage={!issueType} active={issueType ? "issue-types" : undefined} />
        <div className="min-w-0">{content}</div>
      </div>
    </section>
  );
}

function IssueTypesSection({ path, settings }: { path: string; settings: IssueTypeSettings }) {
  return (
    <SettingsSection id="issue-types" title="Issue types"
      description={<p className="text-caption text-muted-foreground">People pick a type when they open an issue. Each type has its own form fields and default labels.</p>}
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
                {item.fields.length + 1} {item.fields.length ? "fields" : "field"}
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
      <p className="text-caption text-muted-foreground">Types appear in this order when someone opens a new issue. Default labels are added automatically.</p>
    </SettingsSection>
  );
}
