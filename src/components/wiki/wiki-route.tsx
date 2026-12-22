import { projectPath, type SearchParams } from "@/lib/project-route";

import { EditWikiPage } from "./edit-page";
import { ProjectWiki } from "./project-wiki";

type Request = {
  readonly params: { readonly owner: string; readonly project: string };
  readonly searchParams: Pick<SearchParams, "has">;
};

/** A page of the Wiki section: the page at the address `page` of `version`, or with `?edit` its editor. */
export function WikiRoute({ request, version, page }: { request: Request; version: string | null; page: string }) {
  const View = request.searchParams.has("edit") ? EditWikiPage : ProjectWiki;
  return <View path={projectPath(request.params)} version={version} page={page} />;
}
