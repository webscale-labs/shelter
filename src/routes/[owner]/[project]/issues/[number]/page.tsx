import { issueDetail } from "$/issues";
import { ProjectIssueDetail } from "@/components/project-issue-detail";
import { projectPath, scopedNumber } from "@/lib/project-route";

import type { PageProps } from "./$types";

export default async function IssuePage({ request, response }: PageProps) {
  const path = projectPath(request.params);
  const number = scopedNumber(request.params.number);
  const detail = number === null ? null : await issueDetail(path, number);
  if (detail === null) return response.notFound();
  return <ProjectIssueDetail path={path} detail={detail} />;
}
