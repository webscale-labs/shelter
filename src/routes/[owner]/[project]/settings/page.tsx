import { dangerSettings, generalSettings, issueTypeSettings } from "$/settings";
import { wikiSettings } from "$/settings_wiki";
import { ProjectSettings, SettingsPanel } from "@/components/project-settings";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

export default async function SettingsPage({ request, response }: PageProps) {
  const path = projectPath(request.params);
  const [general, issueTypes, wiki, danger] = await Promise.all([
    generalSettings(path),
    issueTypeSettings(path),
    wikiSettings(path),
    dangerSettings(path),
  ]);
  if (!general || !issueTypes || !danger) return response.notFound();
  return (
    <ProjectSettings path={path}>
      <SettingsPanel path={path} general={general} issueTypes={issueTypes} wiki={wiki} danger={danger} />
    </ProjectSettings>
  );
}
