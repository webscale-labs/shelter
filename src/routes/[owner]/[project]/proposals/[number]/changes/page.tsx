import { ProjectProposal } from "@/components/proposals/project-proposals";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The changes of a proposal, one at a time. */
export default function ProposalChangesPage({ request, response }: PageProps) {
  return ProjectProposal({
    path: projectPath(request.params),
    number: request.params.number,
    tab: "changes",
    searchParams: request.searchParams,
    notFound: () => response.notFound(),
  });
}
