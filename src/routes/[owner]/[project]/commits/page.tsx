import { projectHref, projectPath, withSearch } from "@/lib/project-route";

import type { PageProps } from "./$types";

/**
 * The former Commits log. The log of a revset is the Code section's Changes rail now, which reads
 * the same `revset` and `offset`, so this is a temporary redirect there that keeps the query.
 */
export default function CommitsPage({ request, response }: PageProps) {
  return response.redirectLocal(withSearch(projectHref(projectPath(request.params), "/code"), request.searchParams));
}
