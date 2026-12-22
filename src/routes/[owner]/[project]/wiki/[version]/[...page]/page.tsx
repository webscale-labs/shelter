import { ProjectWiki } from "@/components/wiki/project-wiki";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** One page of the wiki at `version`; `a/b` is the file `a/b.md` or `a/b/README.md`. */
export default function WikiPage({ request }: PageProps) {
  return (
    <ProjectWiki
      path={projectPath(request.params)}
      version={request.params.version}
      page={request.params.page.join("/")}
    />
  );
}
