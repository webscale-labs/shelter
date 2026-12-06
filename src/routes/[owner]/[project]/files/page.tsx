import { ProjectFiles } from "@/components/project-files";
import { SearchArea } from "@/components/shell/command-palette";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The root directory of the default bookmark. */
export default function FilesPage({ request }: PageProps) {
  return (
    <>
      <SearchArea />
      <ProjectFiles path={projectPath(request.params)} rev={null} file="" />
    </>
  );
}
