import { WikiRoute } from "@/components/wiki/wiki-route";

import type { PageProps } from "./$types";

/** The home page of the wiki's latest version, or the offer to set the wiki up. */
export default function WikiHomePage({ request }: PageProps) {
  return <WikiRoute request={request} version={null} page="" />;
}
