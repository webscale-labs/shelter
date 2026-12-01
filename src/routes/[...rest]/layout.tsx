import { projectHeader } from "$/projects";
import { shellViewer } from "$/viewer";
import { ProjectShell } from "@/components/shell/project-shell";
import { parseProjectRoute } from "@/lib/project-route";

import type { LayoutProps } from "./$types";

/**
 * Project pages: `/{path}` and `/{path}/-/{section}[/…]`. This layout stays mounted while the
 * sections of one project change, so the project header keeps its state and its nav slides. A
 * path that names no project gets the root `not-found.tsx`, in the site shell.
 */
export default async function ProjectLayout({ request, response, children }: LayoutProps) {
  const route = parseProjectRoute(request.params.rest);
  if (route === null) return response.notFound();
  const [project, viewer] = await Promise.all([projectHeader(route.path), shellViewer()]);
  if (project === null) return response.notFound();

  return (
    <ProjectShell project={project} section={route.section} viewer={viewer}>
      {children}
    </ProjectShell>
  );
}
