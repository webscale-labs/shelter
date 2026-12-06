import { NotFoundView } from "@/components/shell/not-found";
import { projectHref, projectPath } from "@/lib/project-route";

import type { NotFoundProps } from "./$types";

/**
 * The 404 page of a project path that names no page of it, such as an unknown section. It
 * renders inside the project layout, so the project header stays above it.
 */
export default function ProjectNotFound({ request }: NotFoundProps) {
  return (
    <NotFoundView
      title="This page wandered off"
      description="This project has no page here. Its sections are in the bar above, and search finds the rest."
      action={{ label: "Go to the overview", href: projectHref(projectPath(request.params)) }}
    />
  );
}
