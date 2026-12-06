import { ProjectFlake } from "@/components/project-flake";
import { SearchArea } from "@/components/shell/command-palette";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The flake of the revision `rev`, which may span segments, like `feature/x`. */
export default function RevisionFlakePage({ request }: PageProps) {
  return (
    <>
      <SearchArea />
      <ProjectFlake path={projectPath(request.params)} rev={request.params.rev.join("/")} />
    </>
  );
}
