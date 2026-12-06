import { ProjectCode } from "@/components/project-code";
import { SearchArea } from "@/components/shell/command-palette";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** A directory or a file of the revision `rev`, beside the Changes rail or the file's sidebar. */
export default function CodeFilePage({ request }: PageProps) {
  return (
    <>
      <SearchArea />
      <ProjectCode
        path={projectPath(request.params)}
        rev={request.params.rev}
        file={request.params.file.join("/")}
        searchParams={request.searchParams}
      />
    </>
  );
}
