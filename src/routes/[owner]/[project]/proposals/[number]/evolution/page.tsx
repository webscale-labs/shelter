import { ProjectProposal } from "@/components/proposals/project-proposals";

import type { PageProps } from "./$types";

export default function ProposalEvolutionPage({ request, response }: PageProps) {
  return ProjectProposal({ request, response, tab: "evolution" });
}
