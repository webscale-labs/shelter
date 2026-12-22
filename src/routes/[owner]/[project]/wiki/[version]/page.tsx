import { ProjectWiki } from "@/components/wiki/project-wiki";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The home page of the wiki at `version`: `latest`, `trunk`, a release tag, or a change ID. */
export default function WikiVersionPage({ request }: PageProps) {
  return <ProjectWiki path={projectPath(request.params)} version={request.params.version} page="" />;
}
