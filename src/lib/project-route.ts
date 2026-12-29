import { href, type DeclaredSearchParams, type HrefValues, type Routes } from "$routes";

/** A read-only URL query: a page request's search params, or a `URLSearchParams` built for a link. */
export type SearchParams = DeclaredSearchParams<string>;

/** The route of a project's overview. Each page of the project is a route below it. */
const PROJECT_ROUTE = "/[owner]/[project]";

/** The params of each project page route below `PROJECT_ROUTE`, by the rest of its route string. */
type ProjectRoutes = {
  [Id in keyof Routes as Id extends `${typeof PROJECT_ROUTE}${infer Rest}` ? Rest : never]: Omit<
    Routes[Id],
    "owner" | "project"
  >;
};

/** A project page route, as the rest of its route string after `/[owner]/[project]`. */
export type ProjectRoute = keyof ProjectRoutes;

/** The sections of a project, each the first route segment of its pages. */
const SECTIONS = ["issues", "wiki", "code", "changes", "proposals", "flake", "scratch", "releases", "settings"] as const;

export type ProjectSection = "overview" | (typeof SECTIONS)[number];

export function projectPath(params: { readonly owner: string; readonly project: string }): string {
  return `${params.owner}/${params.project}`;
}

/** Whether the page route `routeId` is a project page, whose layout gives it the project shell. */
export function isProjectRoute(routeId: string | null): boolean {
  return routeId === PROJECT_ROUTE || (routeId?.startsWith(`${PROJECT_ROUTE}/`) ?? false);
}

/** The section of the project page route `routeId`, or `null` for a page of no section (a 404). */
export function projectSection(routeId: string | null): ProjectSection | null {
  if (routeId === PROJECT_ROUTE) return "overview";
  const section = routeId?.slice(PROJECT_ROUTE.length + 1).split("/")[0];
  return SECTIONS.find((item) => item === section) ?? null;
}

/**
 * The URL of the page `route` of the project at `path` (`owner/project`) with the params of the
 * route, or of the overview without a route: `projectHref(path, "/issues/[number]", { number })`.
 */
export function projectHref(path: string): string;
export function projectHref<Route extends ProjectRoute>(
  path: string,
  route: Route,
  ...params: {} extends ProjectRoutes[Route] ? [] : [HrefValues<ProjectRoutes[Route]>]
): string;
export function projectHref(path: string, route = "", params: object = {}): string {
  const [owner = "", project = ""] = path.split("/");
  const build = href as (route: string, params: object) => string;
  return build(`${PROJECT_ROUTE}${route}`, { owner, project, ...params });
}

/** The flake URL of the project at `path`, pinned to `commit`: `git+https://host/owner/name.git?rev=…`. */
export function flakeUrl(origin: string, path: string, commit: string): string {
  return `git+${origin}${projectHref(path)}.git?rev=${commit}`;
}

/** The project whose pages show the project at `path`: the parent of a subproject (`nea/shelter` of `nea/shelter+wiki`), else itself. */
export function rootPath(path: string): string {
  return path.split("+", 1)[0] ?? path;
}

/** What follows the `+` in the path of a subproject, such as `wiki`; `null` for any other project. */
export function subprojectSlug(path: string): string | null {
  return path.split("+")[1] ?? null;
}

/**
 * The URL of proposal `#number` of the project at `path`, or of its tab `tab`. A subproject numbers
 * its proposals with its parent, whose URL their pages have.
 */
export function proposalHref(path: string, number: number, tab?: "files" | "changes" | "evolution" | "checks"): string {
  const root = rootPath(path);
  return tab ? projectHref(root, `/proposals/[number]/${tab}`, { number }) : projectHref(root, "/proposals/[number]", { number });
}

/** The version of a wiki that `/wiki` opens: what the newest release shows, or trunk. */
export const LATEST_WIKI = "latest";

/** Before the ID of each heading of a wiki page, so that a page can't take an ID of the site. */
export const WIKI_ANCHOR_PREFIX = "doc-";

/**
 * Whether a URL can lead to the wiki page or version `address`: browsers drop the names `.` and `..`
 * from a path. `wikiHref` fails without it. The server only gives out addresses that have a URL, so
 * ask for what a reader typed.
 */
export function hasUrl(address: string): boolean {
  return address.split("/").every((name) => name !== "." && name !== "..");
}

/**
 * The URL of the page `page` (its address, `""` for the home page) of the wiki of the project at
 * `path`, in `version`: `latest`, `trunk`, a release (`releaseWikiVersion`), or a change ID. With
 * `anchor`, the ID of a heading without `WIKI_ANCHOR_PREFIX`, it leads to that heading.
 */
export function wikiHref(path: string, version: string = LATEST_WIKI, page = "", anchor = ""): string {
  if (anchor !== "") return `${wikiHref(path, version, page)}#${WIKI_ANCHOR_PREFIX}${encodeURIComponent(anchor)}`;
  const root = rootPath(path);
  const parts = page.split("/").filter(Boolean);
  if (parts.length > 0) return projectHref(root, "/wiki/[version]/[...page]", { version, page: parts });
  return version === LATEST_WIKI ? projectHref(root, "/wiki") : projectHref(root, "/wiki/[version]", { version });
}

/** The URL of the editor of the page `page` in `version`, as `wikiHref` takes them. The page may be a new one. */
export function wikiEditHref(path: string, version?: string, page?: string): string {
  return `${wikiHref(path, version, page)}?edit`;
}

/** The wiki version of the release `tag`. A tag that is a version of its own needs the prefix `tag:`. */
export function releaseWikiVersion(tag: string): string {
  return tag === LATEST_WIKI || tag === "trunk" ? `tag:${tag}` : tag;
}

/**
 * The URL of `file` (a `/`-separated path, `""` for the root) of the revision `rev` in the Code
 * section, with the query `search` (the Changes rail's `revset` and `offset`) when it has any.
 */
export function codeHref(path: string, rev: string, file = "", search?: SearchParams): string {
  const parts = file.split("/").filter(Boolean);
  const url =
    parts.length > 0
      ? projectHref(path, "/code/[rev]/[...file]", { rev, file: parts })
      : projectHref(path, "/code/[rev]", { rev });
  return withSearch(url, search);
}

export function changeHref(path: string, commitId: string): string {
  return projectHref(path, "/changes/[...rev]", { rev: [commitRev(commitId)] });
}

export function scratchHref(path: string, id: number): string {
  return projectHref(path, "/scratch/[id]", { id });
}

/** `url` with the query `search`, when it has any. */
export function withSearch(url: string, search?: SearchParams): string {
  const query = search?.toString();
  return query ? `${url}?${query}` : url;
}

/** The reply `id` of an issue, on whichever page of the replies it is. */
export function replyHref(path: string, number: number, id: string): string {
  return `${withSearch(projectHref(path, "/issues/[number]", { number }), new URLSearchParams({ reply: id }))}#reply-${id}`;
}

/** The largest issue or proposal number and page offset: the server keeps them as `i32`. */
const MAX_I32 = 2147483647;

/** The issue or proposal number in the route param `value`, or `null` when it is not one. */
export function scopedNumber(value: string): number | null {
  const number = Number(value);
  return /^[1-9][0-9]*$/.test(value) && number <= MAX_I32 ? number : null;
}

/** The `?offset=` of a paged list: a whole number from 0 to `MAX_I32`, 0 when absent or malformed. */
export function pageOffset(searchParams: Pick<SearchParams, "get">): number {
  return Math.min(MAX_I32, Math.max(0, Number.parseInt(searchParams.get("offset") ?? "0", 10) || 0));
}

/**
 * The revision that names the commit with the full ID `commitId` and nothing else, also as a part
 * of a longer revset, where a plain ID would name a bookmark or tag of that name first.
 */
export function commitRev(commitId: string): string {
  return `commit_id(${commitId})`;
}

export function rawHref(path: string, commitId: string, file: string): string {
  return href("/api/v1/projects/[...rest]", {
    rest: [...path.split("/"), "raw", commitRev(commitId), ...file.split("/")],
  });
}

/** The tag `new` is in the URL as `tag:new`, since `/releases/new` is the form. No tag has a `:`. */
export function releaseHref(path: string, tag: string): string {
  return projectHref(path, "/releases/[...tag]", { tag: tag === "new" ? ["tag:new"] : tag.split("/") });
}

/** The tag that the segments of a `releaseHref` name. */
export function releaseTag(segments: readonly string[]): string {
  return segments.join("/").replace(/^tag:/, "");
}

export function releaseDownloadHref(path: string, tag: string, name: string): string {
  return href("/api/v1/projects/[...rest]", { rest: [...path.split("/"), "releases", tag, name] });
}

export function projectCacheHref(path: string): string {
  return href("/api/v1/projects/[...rest]", { rest: [...path.split("/"), "nix-cache"] });
}

/** The URL of a badge image of the project, such as `checks.svg`. */
export function badgeHref(path: string, file: string): string {
  return href("/api/v1/projects/[...rest]", { rest: [...path.split("/"), "badges", file] });
}

/**
 * The URL of the Compare page from `from` to `to` (revisions as typed). With both commit IDs
 * (`fromId`, `toId`) the link is pinned; otherwise the page pins the sides it lacks to the
 * commits their revisions name when it opens.
 */
export function compareHref(
  path: string,
  query: {
    from?: string;
    to?: string;
    fromId?: string | null;
    toId?: string | null;
    tab?: "changes" | "files";
  },
): string {
  const search = new URLSearchParams();
  if (query.from) search.set("from", query.from);
  if (query.to) search.set("to", query.to);
  if (query.fromId) search.set("fromId", query.fromId);
  if (query.toId) search.set("toId", query.toId);
  if (query.tab === "files") search.set("tab", "files");
  return withSearch(projectHref(path, "/compare"), search);
}

/** `url` when it is a path on this site (one leading `/`, not `//` or `/\`), else `null`. */
export function localPath(url: string): string | null {
  return url.startsWith("/") && url[1] !== "/" && url[1] !== "\\" ? url : null;
}

/** The directories above `file` (a `/`-separated repository path), from the root (`""`). */
export function parentDirs(file: string): string[] {
  const parts = file.split("/").filter(Boolean);
  return parts.map((_, index) => parts.slice(0, index).join("/"));
}

/**
 * Resolves the relative URL `target` of a document at `file` against its directory, as a
 * `/`-separated repository path, or `null` when it climbs above the root or has a malformed
 * escape. A query or fragment is dropped.
 */
export function resolveRepoPath(file: string, target: string): string | null {
  const [clean] = target.split(/[?#]/, 1);
  // Decoded first, because an escaped `.` or `/` counts as the character, in browsers too.
  let decoded: string;
  try {
    decoded = decodeURIComponent(clean);
  } catch {
    return null;
  }
  const parts = clean.startsWith("/") ? [] : file.split("/").slice(0, -1);
  for (const part of decoded.split("/")) {
    if (part === "" || part === ".") continue;
    if (part !== "..") parts.push(part);
    else if (parts.pop() === undefined) return null;
  }
  return parts.join("/");
}
