import { ProposalIndex } from "@/components/proposals/index-page";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The proposals of a project. */
export default function ProposalsPage({ request }: PageProps) {
  return <ProposalIndex path={projectPath(request.params)} searchParams={request.searchParams} />;
}
