import { ProjectCommits } from "@/components/project-commits";
import { ProjectFiles } from "@/components/project-files";
import { ProjectFlake } from "@/components/project-flake";
import { ProjectIssues } from "@/components/project-issues";
import { ProjectOverview } from "@/components/project-overview";
import { ProjectProposals } from "@/components/proposals/project-proposals";
import { ProjectSettings } from "@/components/project-settings";
import { SearchArea } from "@/components/shell/command-palette";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { type ProjectSection, parseProjectRoute, sectionSegments } from "@/lib/project-route";

import type { PageProps } from "./$types";

const SECTION_TITLES: Record<ProjectSection, string> = {
  overview: "Overview",
  issues: "Issues",
  files: "Files",
  commits: "Commits",
  proposals: "Proposals",
  flake: "Flake",
  releases: "Releases",
  settings: "Project settings",
};

/**
 * The section pages of a project. Each one lands here inside the project shell; a URL that names
 * no section gets the project's `not-found.tsx`, inside the shell too.
 */
export default async function ProjectPage({ request, response }: PageProps) {
  const route = parseProjectRoute(request.params.rest);
  if (route === null || route.section === null) return response.notFound();
  if (route.section === "issues") {
    return ProjectIssues({
      path: route.path,
      segments: sectionSegments(request.params.rest),
      searchParams: request.searchParams,
      notFound: () => response.notFound(),
    });
  }
  if (route.section === "proposals") {
    return ProjectProposals({
      path: route.path,
      segments: sectionSegments(request.params.rest),
      searchParams: request.searchParams,
      notFound: () => response.notFound(),
    });
  }
  if (route.section === "settings") {
    return ProjectSettings({
      path: route.path,
      segments: sectionSegments(request.params.rest),
      notFound: () => response.notFound(),
    });
  }

  return (
    <>
      <SearchArea />
      {route.section === "overview" ? (
        <ProjectOverview path={route.path} />
      ) : route.section === "files" ? (
        <ProjectFiles path={route.path} segments={sectionSegments(request.params.rest)} />
      ) : route.section === "commits" ? (
        <ProjectCommits
          path={route.path}
          segments={sectionSegments(request.params.rest)}
          searchParams={request.searchParams}
        />
      ) : route.section === "flake" ? (
        <ProjectFlake path={route.path} segments={sectionSegments(request.params.rest)} />
      ) : (
        <Empty className="border border-dashed border-border bg-card">
          <EmptyHeader>
            <EmptyTitle>{SECTION_TITLES[route.section]}</EmptyTitle>
            <EmptyDescription>This page of the project isn't built yet.</EmptyDescription>
          </EmptyHeader>
        </Empty>
      )}
    </>
  );
}
