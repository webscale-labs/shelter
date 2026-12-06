import { ProjectCompare, compareQuery, pinCompare } from "@/components/project-compare";
import { SearchArea } from "@/components/shell/command-palette";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/**
 * Two revisions compared: the changes between them and their tree diff. A URL that names the
 * revisions without their commit IDs redirects to the one pinned to the commits they name now.
 */
export default async function ComparePage({ request, response }: PageProps) {
  const path = projectPath(request.params);
  const query = compareQuery(request.searchParams);
  const pinned = await pinCompare(path, query);
  if (pinned?.kind === "redirect") return response.redirectLocal(pinned.href);
  return (
    <>
      <SearchArea />
      <ProjectCompare path={path} query={query} problem={pinned?.kind === "error" ? pinned : null} />
    </>
  );
}
