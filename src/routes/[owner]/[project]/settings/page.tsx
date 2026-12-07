import { ProjectSettings } from "@/components/project-settings";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The settings of a project, every section on one page. */
export default function SettingsPage({ request, response }: PageProps) {
  return ProjectSettings({ path: projectPath(request.params), notFound: () => response.notFound() });
}
