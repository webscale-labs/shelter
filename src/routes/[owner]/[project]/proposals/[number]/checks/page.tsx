import { ProjectProposal } from "@/components/proposals/project-proposals";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The merge gates of a proposal's groups. */
export default function ProposalChecksPage({ request, response }: PageProps) {
  return ProjectProposal({
    path: projectPath(request.params),
    number: request.params.number,
    tab: "checks",
    searchParams: request.searchParams,
    notFound: () => response.notFound(),
  });
}
