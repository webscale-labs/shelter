import { ProjectRelease } from "@/components/project-releases";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** One release. A tag may span segments, like `release/1.0`. */
export default function ReleasePage({ request }: PageProps) {
  return <ProjectRelease path={projectPath(request.params)} tag={request.params.tag.join("/")} />;
}
