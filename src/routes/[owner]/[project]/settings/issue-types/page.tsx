import { ProjectSettings } from "@/components/project-settings";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The issue types of a project. */
export default function IssueTypesPage({ request, response }: PageProps) {
  return ProjectSettings({ path: projectPath(request.params), section: "issue-types", notFound: () => response.notFound() });
}
