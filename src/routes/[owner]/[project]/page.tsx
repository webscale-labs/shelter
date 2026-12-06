import { ProjectOverview } from "@/components/project-overview";
import { SearchArea } from "@/components/shell/command-palette";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The overview of a project, inside the project shell. */
export default function ProjectOverviewPage({ request }: PageProps) {
  return (
    <>
      <SearchArea />
      <ProjectOverview path={projectPath(request.params)} />
    </>
  );
}
