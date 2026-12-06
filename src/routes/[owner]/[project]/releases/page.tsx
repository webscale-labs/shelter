import { ProjectReleases } from "@/components/project-releases";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The releases of a project; `?q=` searches their tags, titles, and notes. */
export default function ReleasesPage({ request }: PageProps) {
  return <ProjectReleases path={projectPath(request.params)} query={request.searchParams.get("q") ?? ""} />;
}
