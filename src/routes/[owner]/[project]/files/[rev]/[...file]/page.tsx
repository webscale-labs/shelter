import { codeHref, projectPath } from "@/lib/project-route";

import type { PageProps } from "./$types";

/** The former Files section, now the Code section: a temporary redirect that keeps the path and query. */
export default function FilePage({ request, response }: PageProps) {
  const { rev, file } = request.params;
  return response.redirectLocal(codeHref(projectPath(request.params), rev, file.join("/"), request.searchParams));
}
