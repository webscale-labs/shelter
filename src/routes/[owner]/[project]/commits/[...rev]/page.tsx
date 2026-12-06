import { CommitDiff } from "@/components/project-commits";
import { SearchArea } from "@/components/shell/command-palette";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** One commit and its changes against its parents. A revision may span segments, like `feature/x`. */
export default function CommitPage({ request }: PageProps) {
  return (
    <>
      <SearchArea />
      <CommitDiff path={projectPath(request.params)} rev={request.params.rev.join("/")} />
    </>
  );
}
