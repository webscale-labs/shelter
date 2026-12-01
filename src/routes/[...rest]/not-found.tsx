import { siteLinks } from "@/components/shell/links";
import { NotFoundView } from "@/components/shell/not-found";
import { parseProjectRoute, projectHref } from "@/lib/project-route";

import type { NotFoundProps } from "./$types";

/**
 * The 404 page of a project path that names no page of it, such as an unknown section. It
 * renders inside the project layout, so the project header stays above it.
 */
export default function ProjectNotFound({ request }: NotFoundProps) {
  // The project layout only renders for a path that names a project.
  const route = parseProjectRoute(request.params.rest);

  return (
    <NotFoundView
      title="This page wandered off"
      description="This project has no page here. Its sections are in the bar above, and search finds the rest."
      action={
        route === null
          ? { label: "Go to your projects", href: siteLinks.home }
          : { label: "Go to the overview", href: projectHref(route.path) }
      }
    />
  );
}
