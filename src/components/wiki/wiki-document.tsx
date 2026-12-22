import type { WikiLink } from "$/wiki";

import { type LinkTarget, Markdown, scanMarkdown } from "@/components/markdown";
import { TypographyH1 } from "@/components/ui/typography";
import { codeHref, commitRev, rawHref, wikiHref } from "@/lib/project-route";

/** Before the ID of each heading of a page, so that a page can't take an ID of the site. */
const ANCHOR_PREFIX = "doc-";

/** What one call of `wikiLinks` takes (`src/server/wiki.rs`). A page with more shows the rest as text. */
const MAX_LINKS = 1_000;
const MAX_LINK_BYTES = 2_048;

/** Where the relative URLs of a page lead, as `wikiLinks` answers. */
export type LinkChecks = ReadonlyMap<string, WikiLink>;

/** The relative URLs of the page `text`, to ask `wikiLinks` for. */
export function linkTargets(text: string): string[] {
  const encoder = new TextEncoder();
  return scanMarkdown(text)
    .targets.filter((target) => encoder.encode(target).length <= MAX_LINK_BYTES)
    .slice(0, MAX_LINKS);
}

/**
 * The page `text` of a wiki, as its readers see it. `page` is its address, and `commitId` the commit
 * in which `links` were looked up. A page without a title of its own gets one from its address.
 */
export function WikiDocument({
  path,
  wikiPath,
  version,
  commitId,
  page,
  text,
  links,
}: {
  path: string;
  wikiPath: string;
  version: string;
  commitId: string;
  page: string;
  text: string;
  links: LinkChecks;
}) {
  const resolveLink = (target: string): LinkTarget => {
    const link = links.get(target);
    if (link === undefined) return null;
    if (link.path === null) return { missing: true, href: null };
    const fragment = target.split("#")[1];
    if (link.kind === "file") {
      return codeHref(wikiPath, commitRev(commitId), link.path) + (fragment ? `#${fragment}` : "");
    }
    const href = wikiHref(path, version, link.path);
    if (link.kind === "missing") return { missing: true, href };
    return href + (fragment ? `#${ANCHOR_PREFIX}${fragment}` : "");
  };
  const resolveImage = (target: string) => {
    const link = links.get(target);
    return link?.kind === "file" && link.path !== null ? rawHref(wikiPath, commitId, link.path) : null;
  };
  return (
    <div className="min-w-0">
      {!scanMarkdown(text).titled && <TypographyH1 className="mb-4">{pageTitle(page)}</TypographyH1>}
      {text.trim() === "" ? (
        <p className="text-label text-muted-foreground">This page is empty.</p>
      ) : (
        <Markdown text={text} resolveLink={resolveLink} resolveImage={resolveImage} anchorPrefix={ANCHOR_PREFIX} />
      )}
    </div>
  );
}

/** The name of a page or folder for readers: `getting-started` is "Getting started". */
export function labelOf(name: string): string {
  const words = name.replace(/[-_]+/g, " ").trim() || name;
  return words.charAt(0).toUpperCase() + words.slice(1);
}

export function pageTitle(address: string): string {
  return address === "" ? "Home" : labelOf(address.split("/").at(-1) ?? address);
}
