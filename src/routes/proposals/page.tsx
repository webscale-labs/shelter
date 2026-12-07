import { PersonalProposals } from "@/components/personal-proposals";

import type { PageProps } from "./$types";

export default function PersonalProposalsPage({ request }: PageProps) {
  return <PersonalProposals searchParams={request.searchParams} />;
}
