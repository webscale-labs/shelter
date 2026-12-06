import { codeHref, projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The former Files section, now the Code section: a temporary redirect that keeps the query. */
export default function RevisionFilesPage({ request, response }: PageProps) {
  return response.redirectLocal(codeHref(projectPath(request.params), request.params.rev, "", request.searchParams));
}
