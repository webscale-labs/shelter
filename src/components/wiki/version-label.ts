import type { ShownVersion } from "$/wiki";

import { shortId } from "@/lib/format";
import { LATEST_WIKI } from "@/lib/project-route";

/** What readers call the version of a wiki: "Latest · v1.0", "v1.0", "trunk", or "Change zkmwnhqn". */
export function versionLabel(version: ShownVersion): string {
  if (version.kind === "trunk") return "trunk";
  if (version.kind === "release") return version.requested === LATEST_WIKI ? `Latest · ${version.name}` : version.name;
  return version.commit === null ? version.requested : `Change ${shortId(version.name)}`;
}
