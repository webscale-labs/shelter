import { ProjectProposal } from "@/components/proposals/project-proposals";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

export default function ProposalEvolutionPage({ request, response }: PageProps) {
  return ProjectProposal({
    path: projectPath(request.params),
    number: request.params.number,
    tab: "evolution",
    searchParams: request.searchParams,
    notFound: () => response.notFound(),
  });
}
