import { issueTypeSettings } from "$/settings";
import { ProjectSettings } from "@/components/project-settings";
import { IssueTypeEditor } from "@/components/project-settings-issue-type";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The editor of the issue type `key`, or of a new one for `new`. */
export default async function IssueTypePage({ request, response }: PageProps) {
  const path = projectPath(request.params);
  const { key } = request.params;
  const settings = await issueTypeSettings(path);
  const template = settings?.types.find((item) => item.key === key);
  if (!settings || (!template && key !== "new")) return response.notFound();
  const labels = [...new Set([...settings.labels, ...settings.types.flatMap((item) => item.labels)])].sort();
  return (
    <ProjectSettings path={path} editingIssueType>
      <IssueTypeEditor key={`${settings.projectId}:${key}`} path={path} projectId={settings.projectId}
        template={template} availableLabels={labels} />
    </ProjectSettings>
  );
}
