import { ProjectFlake } from "@/components/project-flake";
import { SearchArea } from "@/components/shell/command-palette";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The flake of the default bookmark. */
export default function FlakePage({ request }: PageProps) {
  return (
    <>
      <SearchArea />
      <ProjectFlake path={projectPath(request.params)} rev={null} />
    </>
  );
}
