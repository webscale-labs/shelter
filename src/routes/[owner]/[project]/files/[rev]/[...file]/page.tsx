import { ProjectFiles } from "@/components/project-files";
import { SearchArea } from "@/components/shell/command-palette";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** A directory or a file of the revision `rev`. */
export default function FilePage({ request }: PageProps) {
  return (
    <>
      <SearchArea />
      <ProjectFiles path={projectPath(request.params)} rev={request.params.rev} file={request.params.file.join("/")} />
    </>
  );
}
