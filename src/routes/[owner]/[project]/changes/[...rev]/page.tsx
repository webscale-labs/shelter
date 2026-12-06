import { CommitDiff } from "@/components/project-commits";
import { SearchArea } from "@/components/shell/command-palette";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** One change and its diff against its parents. A revision may span segments, like `feature/x`. */
export default function ChangePage({ request }: PageProps) {
  return (
    <>
      <SearchArea />
      <CommitDiff path={projectPath(request.params)} rev={request.params.rev.join("/")} />
    </>
  );
}
