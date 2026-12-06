import { ProjectIssues } from "@/components/project-issues";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The issues of a project. */
export default function IssuesPage({ request }: PageProps) {
  return <ProjectIssues path={projectPath(request.params)} searchParams={request.searchParams} />;
}
