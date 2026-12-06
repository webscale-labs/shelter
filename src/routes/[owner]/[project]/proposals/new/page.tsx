import { NewProposal } from "@/components/proposals/index-page";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** Opens a proposal from a bookmark (`?bookmark=`). */
export default function NewProposalPage({ request }: PageProps) {
  return <NewProposal path={projectPath(request.params)} searchParams={request.searchParams} />;
}
