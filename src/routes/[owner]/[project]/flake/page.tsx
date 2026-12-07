import { ProjectFlake } from "@/components/project-flake";
import { SearchArea } from "@/components/shell/command-palette";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

export default function FlakePage({ request }: PageProps) {
  return (
    <>
      <SearchArea />
      <ProjectFlake path={projectPath(request.params)} rev={null} />
    </>
  );
}
