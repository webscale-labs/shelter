import { CreateIssueDialog } from "@/components/create-issue-dialog";
import { ProjectIssues } from "@/components/project-issues";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The issues of a project, with the dialog that creates one open on the issue type `template`. */
export default function NewIssueOfTypePage({ request }: PageProps) {
  const path = projectPath(request.params);
  const { template } = request.params;
  return (
    <ProjectIssues
      path={path}
      searchParams={request.searchParams}
      renderDialog={(templates, back) => (
        <CreateIssueDialog key={template} path={path} templates={templates} initial={template} back={back} />
      )}
    />
  );
}
