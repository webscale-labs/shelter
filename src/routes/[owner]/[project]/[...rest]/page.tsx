import { ProjectCommits } from "@/components/project-commits";
import { ProjectFiles } from "@/components/project-files";
import { ProjectFlake } from "@/components/project-flake";
import { ProjectIssues } from "@/components/project-issues";
import { ProjectProposals } from "@/components/proposals/project-proposals";
import { ProjectSettings } from "@/components/project-settings";
import { SearchArea } from "@/components/shell/command-palette";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { type ProjectSection, projectPath, projectSection } from "@/lib/project-route";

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
 * The section pages of a project, `/{owner}/{project}/{section}[/…]`. Each one lands here inside
 * the project shell; a URL that names no section gets the project's `not-found.tsx`, inside the
 * shell too.
 */
export default async function ProjectSectionPage({ request, response }: PageProps) {
  const section = projectSection(request.pathname);
  if (section === null || section === "overview") return response.notFound();
  const path = projectPath(request.params);
  const segments = request.params.rest.slice(1);
  if (section === "issues") {
    return ProjectIssues({
      path,
      segments,
      searchParams: request.searchParams,
      notFound: () => response.notFound(),
    });
  }
  if (section === "proposals") {
    return ProjectProposals({
      path,
      segments,
      searchParams: request.searchParams,
      notFound: () => response.notFound(),
    });
  }
  if (section === "settings") {
    return ProjectSettings({ path, segments, notFound: () => response.notFound() });
  }

  return (
    <>
      <SearchArea />
      {section === "files" ? (
        <ProjectFiles path={path} segments={segments} />
      ) : section === "commits" ? (
        <ProjectCommits path={path} segments={segments} searchParams={request.searchParams} />
      ) : section === "flake" ? (
        <ProjectFlake path={path} segments={segments} />
      ) : (
        <Empty className="border border-dashed border-border bg-card">
          <EmptyHeader>
            <EmptyTitle>{SECTION_TITLES[section]}</EmptyTitle>
            <EmptyDescription>This page of the project isn't built yet.</EmptyDescription>
          </EmptyHeader>
        </Empty>
      )}
    </>
  );
}
