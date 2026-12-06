import { NewRelease } from "@/components/project-releases";
import { projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The release form: a new release, or the draft `?draft=` (its tag). */
export default function NewReleasePage({ request }: PageProps) {
  return <NewRelease path={projectPath(request.params)} draftTag={request.searchParams.get("draft")} />;
}
