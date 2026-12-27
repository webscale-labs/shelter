import { projectHeader } from "$/projects";
import { visitingViewer } from "$/viewer";
import { RepoTag, repoOf } from "@/components/proposals/repo-tag";
import { signInHref } from "@/components/shell/links";
import { ProjectShell } from "@/components/shell/project-shell";
import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { type ProjectRoute, projectHref, projectPath, projectSection, wikiHref } from "@/lib/project-route";

import type { LayoutProps } from "./$types";

/** The pages of a public project that visitors without an account see, as the rest of their routes. */
const OPEN_ROUTES = new Set<string>([
  "",
  "/code",
  "/code/[rev]",
  "/code/[rev]/[...file]",
  "/changes/[...rev]",
  "/releases",
  "/releases/[...tag]",
  "/issues",
  "/issues/[number]",
  "/proposals",
  "/proposals/[number]",
  "/proposals/[number]/files",
  "/proposals/[number]/changes",
  "/wiki",
  "/wiki/[version]",
  "/wiki/[version]/[...page]",
] satisfies ("" | ProjectRoute)[]);

/**
 * Project pages: `/{owner}/{project}` and one route directory per page below it. This layout
 * stays mounted while the pages of one project change, so the project header keeps its state and
 * its nav slides. A path that names no project gets the root `not-found.tsx`, in the site shell.
 *
 * The code, changes, and compare pages of a subproject have the header of its parent, with the
 * parent's Wiki section active, and a line above the page names the subproject. On these pages and
 * in the Wiki section, the header offers to clone the wiki.
 */
export default async function ProjectLayout({ request, response, children }: LayoutProps) {
  const path = projectPath(request.params);
  const [project, viewer] = await Promise.all([projectHeader(path), visitingViewer()]);
  const params = request.searchParams;
  // The server searches only for users.
  const searching = ["q", "author"].some((name) => params.get(name)?.trim()) || params.getAll("label").length > 1;
  // A visitor gets the same answer for a missing project, so it doesn't say whether there is one.
  if (viewer === null && (project === null || params.has("edit") || searching || !OPEN_ROUTES.has(request.routeId?.slice("/[owner]/[project]".length) ?? "none"))) {
    return response.redirectLocal(signInHref(request.pathname, request.searchParams));
  }
  if (project === null) return response.notFound();
  const own = project.path === path;
  const section = own ? projectSection(request.routeId) : "wiki";
  const wiki = own ? `${path}+wiki` : path;

  return (
    <ProjectShell project={project} section={section} clonePath={section === "wiki" && project.hasWiki ? wiki : project.path} viewer={viewer}>
      {project.deleteAt !== null && (
        <Alert tone="danger">
          <AlertTitle>This project will be deleted on <Time value={project.deleteAt} format="dateTime" /></AlertTitle>
          <AlertDescription>You can cancel this in the <a href={`${projectHref(project.path, "/settings")}#danger-zone`}>project settings</a>.</AlertDescription>
        </Alert>
      )}
      {!own && (
        <p className="flex min-w-0 items-center gap-2 text-caption text-muted-foreground">
          <RepoTag repo={repoOf(path)} />
          <a href={wikiHref(path)} className="rounded-sm wrap-anywhere focus-ring hover:text-foreground">{path}</a>
        </p>
      )}
      {children}
    </ProjectShell>
  );
}
