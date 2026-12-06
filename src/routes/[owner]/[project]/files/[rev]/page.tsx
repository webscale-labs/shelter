import { ProjectFiles } from "@/components/project-files";
import { SearchArea } from "@/components/shell/command-palette";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The root directory of the revision `rev`. */
export default function RevisionFilesPage({ request }: PageProps) {
  return (
    <>
      <SearchArea />
      <ProjectFiles path={projectPath(request.params)} rev={request.params.rev} file="" />
    </>
  );
}
