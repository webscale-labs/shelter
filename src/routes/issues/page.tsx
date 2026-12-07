import { AssignedIssues } from "@/components/assigned-issues";

import type { PageProps } from "./$types";

export default function AssignedIssuesPage({ request }: PageProps) {
  return <AssignedIssues searchParams={request.searchParams} />;
}
