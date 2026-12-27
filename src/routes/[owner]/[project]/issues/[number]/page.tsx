import { Fragment } from "react";

import { issueDetail } from "$/issues";
import { projectLiveStamp } from "$/live";
import { LiveRefresh } from "@/components/live-refresh";
import { ProjectIssueDetail } from "@/components/project-issue-detail";
import { projectPath, scopedNumber } from "@/lib/project-route";

import type { PageProps } from "./$types";

export default async function IssuePage({ request, response }: PageProps) {
  const path = projectPath(request.params);
  const number = scopedNumber(request.params.number);
  const detail = number === null ? null : await issueDetail(path, number, request.searchParams.get("reply"));
  if (detail === null) return response.notFound();
  // A visitor's page doesn't refresh by itself: each one would hold a connection.
  const live = detail.viewer === null ? null : await projectLiveStamp.reactive(path);
  // Without the key, the reply form would keep the issue that the viewer came from.
  return (
    <Fragment key={`${path}#${number}`}>
      {live && <LiveRefresh seed={live} />}
      <ProjectIssueDetail path={path} detail={detail} />
    </Fragment>
  );
}
