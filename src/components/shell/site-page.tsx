import type * as React from "react";
import { allProjects } from "$/projects";
import type { ShellViewer } from "$/viewer";

import { type SiteSection, SiteShell } from "./site-shell";

/** `page` in the site shell, with the projects that the palette of `viewer` offers. */
export async function withSiteShell(active: SiteSection | null, page: React.ReactNode, viewer: ShellViewer | null) {
  return (
    <SiteShell viewer={viewer} active={active} projects={await allProjects()}>
      {page}
    </SiteShell>
  );
}
