import { ScratchWorkbench } from "@/components/ci/scratch-workbench";
import { SearchArea } from "@/components/shell/command-palette";
import { projectPath, scopedNumber } from "@/lib/project-route";

import type { PageProps } from "./$types";

export default function ScratchRunPage({ request, response }: PageProps) {
  const id = scopedNumber(request.params.id);
  if (id === null) return response.notFound();
  return (
    <>
      <SearchArea />
      <ScratchWorkbench path={projectPath(request.params)} scratchId={id} />
    </>
  );
}
