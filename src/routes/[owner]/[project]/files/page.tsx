import { projectHref, projectPath, withSearch } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The former Files section, now the Code section: a temporary redirect that keeps the query. */
export default function FilesPage({ request, response }: PageProps) {
  return response.redirectLocal(withSearch(projectHref(projectPath(request.params), "/code"), request.searchParams));
}
