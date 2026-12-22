import { WikiRoute } from "@/components/wiki/wiki-route";

import type { PageProps } from "./$types";

/** The home page of the wiki at `version`: `latest`, `trunk`, a release tag, or a change ID. */
export default function WikiVersionPage({ request }: PageProps) {
  return <WikiRoute request={request} version={request.params.version} page="" />;
}
