import { projectHeader } from "$/projects";
import { shellViewer } from "$/viewer";
import { ProjectShell } from "@/components/shell/project-shell";
import { projectPath, projectSection } from "@/lib/project-route";

import type { LayoutProps } from "./$types";

/**
 * Project pages: `/{owner}/{project}` and `/{owner}/{project}/{section}[/…]`. This layout stays
 * mounted while the sections of one project change, so the project header keeps its state and its
 * nav slides. A path that names no project gets the root `not-found.tsx`, in the site shell.
 */
export default async function ProjectLayout({ request, response, children }: LayoutProps) {
  const [project, viewer] = await Promise.all([projectHeader(projectPath(request.params)), shellViewer()]);
  if (project === null) return response.notFound();

  return (
    <ProjectShell project={project} section={projectSection(request.pathname)} viewer={viewer}>
      {children}
    </ProjectShell>
  );
}
