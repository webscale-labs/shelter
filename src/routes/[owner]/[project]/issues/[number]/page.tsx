import { ProjectIssue } from "@/components/project-issues";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** One issue of a project. */
export default function IssuePage({ request, response }: PageProps) {
  return ProjectIssue({
    path: projectPath(request.params),
    number: request.params.number,
    notFound: () => response.notFound(),
  });
}
