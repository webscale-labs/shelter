import type * as React from "react";
import { allProjects } from "$/projects";
import { shellViewer } from "$/viewer";

import { type SiteSection, SiteShell } from "./site-shell";

/**
 * `page` in the site shell, with the viewer and the projects that the shell reads. Await it in a
 * layout or route file itself, not in a nested component, so the sign-in redirect of a signed-out
 * visitor goes out before the page does.
 */
export async function withSiteShell(active: SiteSection | null, page: React.ReactNode) {
  const [viewer, projects] = await Promise.all([shellViewer(), allProjects()]);
  return (
    <SiteShell viewer={viewer} active={active} projects={projects}>
      {page}
    </SiteShell>
  );
}
