import { ProjectSettings } from "@/components/project-settings";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The general settings of a project. */
export default function SettingsPage({ request, response }: PageProps) {
  return ProjectSettings({ path: projectPath(request.params), section: "", notFound: () => response.notFound() });
}
