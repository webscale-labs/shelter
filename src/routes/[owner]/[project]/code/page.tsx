import { ProjectCode } from "@/components/project-code";
import { SearchArea } from "@/components/shell/command-palette";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The root directory of the default bookmark, beside the Changes rail. */
export default function CodePage({ request }: PageProps) {
  return (
    <>
      <SearchArea />
      <ProjectCode path={projectPath(request.params)} rev={null} file="" searchParams={request.searchParams} />
    </>
  );
}
