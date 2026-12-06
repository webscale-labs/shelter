import { ProjectSettings } from "@/components/project-settings";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The editor of the issue type `key`, or of a new one for `new`. */
export default function IssueTypePage({ request, response }: PageProps) {
  return ProjectSettings({
    path: projectPath(request.params),
    section: "issue-types",
    issueType: request.params.key,
    notFound: () => response.notFound(),
  });
}
