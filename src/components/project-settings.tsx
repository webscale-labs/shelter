import { dangerSettings, generalSettings, issueTypeSettings } from "$/settings";
import { DangerSettingsCard, GeneralSettingsForm } from "@/components/project-settings-controls";
import { IssueTypeEditor } from "@/components/project-settings-issue-type";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { projectHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

const sections = [
  ["", "General"],
  ["trunk-rules", "Trunk rules"],
  ["issue-types", "Issue types"],
  ["danger-zone", "Danger zone"],
] as const;

export type SettingsSection = (typeof sections)[number][0];

/**
 * The settings of the project at `path`: the page `section` (`""` for General), and in Issue
 * types the editor of `issueType` (an issue type's key, or `new`) when given.
 */
export async function ProjectSettings({ path, section, issueType, notFound }: {
  path: string;
  section: SettingsSection;
  issueType?: string;
  notFound: () => React.ReactNode;
}) {
  const base = projectHref(path, "/settings");
  let content: React.ReactNode;
  if (section === "issue-types") {
    const settings = await issueTypeSettings(path);
    if (!settings) return notFound();
    const key = issueType;
    if (key) {
      const template = settings.types.find((item) => item.key === key);
      if (!template && key !== "new") return notFound();
      content = <IssueTypeEditor key={`${settings.projectId}:${key}`} path={path} projectId={settings.projectId}
        template={template} availableLabels={[...new Set([...settings.labels, ...settings.types.flatMap((item) => item.labels)])].sort()} />;
    } else {
      content = (
        <Card className="min-w-0 gap-4 p-4 lg:p-[18px]">
          <div className="flex flex-wrap items-start justify-between gap-3">
            <div>
              <h2 className="font-semibold">Issue types</h2>
              <p className="text-caption text-muted-foreground">People pick a type when they open an issue. Each type has its own form fields and default labels.</p>
            </div>
            <Button size="lg" render={<a href={projectHref(path, "/settings/issue-types/[key]", { key: "new" })} />}>New issue type</Button>
          </div>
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
        </Card>
      );
    }
  } else if (section === "danger-zone") {
    const settings = await dangerSettings(path);
    if (!settings) return notFound();
    content = <DangerSettingsCard key={settings.deleteAt ?? settings.projectId} path={path} settings={settings} />;
  } else {
    const settings = await generalSettings(path, section === "");
    if (!settings) return notFound();
    content = <GeneralSettingsForm key={`${settings.id}:${section}`} path={path} settings={settings} trunkOnly={section === "trunk-rules"} />;
  }
  return (
    <section aria-labelledby="project-settings-title" className="flex min-w-0 flex-col gap-4 md:gap-5">
      <header className="flex items-center justify-between gap-2">
        <h1 id="project-settings-title" className="font-display text-tab">Project settings</h1>
        <span className="text-caption text-muted-foreground">Maintainers only</span>
      </header>
      <div className="grid min-w-0 items-start gap-4 md:grid-cols-[11rem_minmax(0,1fr)] lg:grid-cols-[15rem_minmax(0,1fr)] lg:gap-6">
        <nav aria-label="Project settings sections" className="flex min-w-0 gap-0.5 overflow-x-auto rounded-md border bg-secondary p-0.5 md:flex-col md:bg-card md:p-2">
          {sections.map(([id, label]) => (
            <a key={id} href={id ? `${base}/${id}` : base} aria-current={section === id ? "page" : undefined}
              className={cn("whitespace-nowrap rounded-sm px-2 py-1 text-caption focus-ring md:px-2.5 md:py-2 md:text-label",
                section === id ? "bg-background text-foreground md:bg-secondary md:font-semibold" : "text-muted-foreground hover:bg-background/60 md:text-foreground md:hover:bg-secondary/60")}>
              {label}
            </a>
          ))}
        </nav>
        <div className="min-w-0">{content}</div>
      </div>
    </section>
  );
}
