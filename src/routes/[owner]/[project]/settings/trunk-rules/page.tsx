import { ProjectSettings } from "@/components/project-settings";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The trunk rules of a project. */
export default function TrunkRulesPage({ request, response }: PageProps) {
  return ProjectSettings({ path: projectPath(request.params), section: "trunk-rules", notFound: () => response.notFound() });
}
