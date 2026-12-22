import { ProjectWiki } from "@/components/wiki/project-wiki";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The home page of the wiki's latest version, or the offer to set the wiki up. */
export default function WikiHomePage({ request }: PageProps) {
  return <ProjectWiki path={projectPath(request.params)} version={null} page="" />;
}
