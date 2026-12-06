import { ProjectProposal } from "@/components/proposals/project-proposals";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The files a proposal changes, for review. */
export default function ProposalFilesPage({ request, response }: PageProps) {
  return ProjectProposal({
    path: projectPath(request.params),
    number: request.params.number,
    tab: "files",
    searchParams: request.searchParams,
    notFound: () => response.notFound(),
  });
}
