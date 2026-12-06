import { ProjectProposal } from "@/components/proposals/project-proposals";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The conversation of a proposal. */
export default function ProposalPage({ request, response }: PageProps) {
  return ProjectProposal({
    path: projectPath(request.params),
    number: request.params.number,
    tab: "conversation",
    searchParams: request.searchParams,
    notFound: () => response.notFound(),
  });
}
