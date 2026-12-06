import { projectHref, projectPath, withSearch } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The former page of one commit, now `/changes/{rev}`: a temporary redirect that keeps the query. */
export default function CommitPage({ request, response }: PageProps) {
  const href = projectHref(projectPath(request.params), "/changes/[...rev]", { rev: request.params.rev });
  return response.redirectLocal(withSearch(href, request.searchParams));
}
