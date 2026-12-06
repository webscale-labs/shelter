import { ProjectCommits } from "@/components/project-commits";
import { SearchArea } from "@/components/shell/command-palette";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The commits of a revset, a page at a time. */
export default function CommitsPage({ request }: PageProps) {
  return (
    <>
      <SearchArea />
      <ProjectCommits path={projectPath(request.params)} searchParams={request.searchParams} />
    </>
  );
}
