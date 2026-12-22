import { projectHeader } from "$/projects";
import { shellViewer } from "$/viewer";
import { RepoTag, repoOf } from "@/components/proposals/repo-tag";
import { ProjectShell } from "@/components/shell/project-shell";
import { projectPath, projectSection } from "@/lib/project-route";

import type { LayoutProps } from "./$types";

/**
 * Project pages: `/{owner}/{project}` and one route directory per page below it. This layout
 * stays mounted while the pages of one project change, so the project header keeps its state and
 * its nav slides. A path that names no project gets the root `not-found.tsx`, in the site shell.
 *
 * The code, changes, and compare pages of a subproject have the header of its parent. The parent's
 * sections are not theirs, so none is active, and a line above the page names the subproject.
 */
export default async function ProjectLayout({ request, response, children }: LayoutProps) {
  const path = projectPath(request.params);
  const [project, viewer] = await Promise.all([projectHeader(path), shellViewer()]);
  if (project === null) return response.notFound();
  const own = project.path === path;

  return (
    <ProjectShell project={project} section={own ? projectSection(request.routeId) : null} viewer={viewer}>
      {!own && (
        <p className="flex min-w-0 items-center gap-2 text-caption text-muted-foreground">
          <RepoTag repo={repoOf(path)} />
          <span className="wrap-anywhere">{path}</span>
        </p>
      )}
      {children}
    </ProjectShell>
  );
}
