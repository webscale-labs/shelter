import { projectLiveStamp } from "$/live";
import { wikiEditor } from "$/wiki_edit";

import { LiveRefresh } from "@/components/live-refresh";
import { settle } from "@/components/problem";
import { SearchArea } from "@/components/shell/command-palette";
import { LATEST_WIKI } from "@/lib/project-route";

import { WikiEditor } from "./wiki-editor";

/**
 * The editor of the page `page` (its address, `""` for the home page) of the wiki of the project at
 * `path` in `version` (`null` for the latest). It refreshes when the wiki or the settings of the
 * project change, and the editor keeps what its user typed.
 */
export async function EditWikiPage({ path, version, page }: { path: string; version: string | null; page: string }) {
  const [view, live] = await Promise.all([settle(wikiEditor(path, version, page)), projectLiveStamp.reactive(path)]);
  const asked = version ?? LATEST_WIKI;
  return (
    <>
      <SearchArea />
      <LiveRefresh seed={live} />
      <WikiEditor key={JSON.stringify([path, asked, page])} path={path} version={asked} asked={page} view={view} />
    </>
  );
}
