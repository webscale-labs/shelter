import { ProjectSettings } from "@/components/project-settings";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** Deleting a project. */
export default function DangerZonePage({ request, response }: PageProps) {
  return ProjectSettings({ path: projectPath(request.params), section: "danger-zone", notFound: () => response.notFound() });
}
