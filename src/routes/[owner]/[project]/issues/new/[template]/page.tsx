import { ProjectIssues } from "@/components/project-issues";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The issues of a project, with the dialog that creates one open on the issue type `template`. */
export default function NewIssueOfTypePage({ request }: PageProps) {
  return (
    <ProjectIssues
      path={projectPath(request.params)}
      searchParams={request.searchParams}
      create={{ template: request.params.template }}
    />
  );
}
