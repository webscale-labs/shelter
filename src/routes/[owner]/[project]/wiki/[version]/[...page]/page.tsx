import { WikiRoute } from "@/components/wiki/wiki-route";

import type { PageProps } from "./$types";

/** One page of the wiki at `version`; `a/b` is the file `a/b.md` or `a/b/README.md`. */
export default function WikiPage({ request }: PageProps) {
  const { version, page } = request.params;
  return <WikiRoute request={request} version={version} page={page.join("/")} />;
}
