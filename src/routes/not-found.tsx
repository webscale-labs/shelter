import { visitingViewer } from "$/viewer";
import { siteLinks } from "@/components/shell/links";
import { NotFoundView } from "@/components/shell/not-found";
import { withSiteShell } from "@/components/shell/site-page";
import { isProjectRoute } from "@/lib/project-route";

import type { NotFoundProps } from "./$types";

/**
 * The 404 page outside any project. The root layout puts the site shell around it, except under
 * `/[owner]/[project]`, whose layout gives a project its own shell: a path that names no project lands
 * here with neither, so the page brings the site shell itself.
 */
export default async function NotFound({ request }: NotFoundProps) {
  const page = (
    <NotFoundView
      title="This page wandered off"
      description="It may be private, deleted, or a figment of your imagination."
      action={{ label: "Go to your projects", href: siteLinks.home }}
    />
  );
  return isProjectRoute(request.routeId) ? await withSiteShell(null, page, await visitingViewer()) : page;
}
