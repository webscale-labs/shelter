import { CreateIssueDialog } from "@/components/create-issue-dialog";
import { ProjectIssues } from "@/components/project-issues";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The issues of a project, with the dialog that creates one open. */
export default function NewIssuePage({ request }: PageProps) {
  const path = projectPath(request.params);
  return (
    <ProjectIssues
      path={path}
      searchParams={request.searchParams}
      renderDialog={(templates, back) => <CreateIssueDialog path={path} templates={templates} back={back} />}
    />
  );
}
