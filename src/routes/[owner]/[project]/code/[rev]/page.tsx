import { ProjectCode } from "@/components/project-code";
import { SearchArea } from "@/components/shell/command-palette";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The root directory of the revision `rev`, beside the Changes rail. */
export default function RevisionCodePage({ request }: PageProps) {
  return (
    <>
      <SearchArea />
      <ProjectCode
        path={projectPath(request.params)}
        rev={request.params.rev}
        file=""
        searchParams={request.searchParams}
      />
    </>
  );
}
