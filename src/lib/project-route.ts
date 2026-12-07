import type { ProjectRefs } from "$/reads";
import { href, type HrefValues, type Routes } from "$routes";
import type { RevsetRefs } from "@/components/revset-field";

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
const SECTIONS = ["issues", "code", "changes", "proposals", "flake", "releases", "settings"] as const;

export type ProjectSection = "overview" | (typeof SECTIONS)[number];

/** The project path `owner/project` of the params of a project route. */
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

/**
 * The URL of `file` (a `/`-separated path, `""` for the root) of the revision `rev` in the Code
 * section, with the query `search` (the Changes rail's `revset` and `offset`) when it has any.
 */
export function codeHref(path: string, rev: string, file = "", search?: Query): string {
  const parts = file.split("/").filter(Boolean);
  const url =
    parts.length > 0
      ? projectHref(path, "/code/[rev]/[...file]", { rev, file: parts })
      : projectHref(path, "/code/[rev]", { rev });
  return withSearch(url, search);
}

/** The URL of the change of the commit `commitId`: the commit and its diff. */
export function changeHref(path: string, commitId: string): string {
  return projectHref(path, "/changes/[...rev]", { rev: [commitRev(commitId)] });
}

/** A URL query: `URLSearchParams`, or the search params of a page's request. */
type Query = { toString(): string };

/** `url` with the query `search`, when it has any. */
export function withSearch(url: string, search?: Query): string {
  const query = search?.toString();
  return query ? `${url}?${query}` : url;
}

/** The largest issue or proposal number and page offset: the server keeps them as `i32`. */
const MAX_I32 = 2147483647;

/** The issue or proposal number in the route param `value`, or `null` when it is not one. */
export function scopedNumber(value: string): number | null {
  const number = Number(value);
  return /^[1-9][0-9]*$/.test(value) && number <= MAX_I32 ? number : null;
}

/** The `?offset=` of a paged list: a whole number from 0 to `MAX_I32`, 0 when absent or malformed. */
export function pageOffset(searchParams: { get(name: string): string | null }): number {
  return Math.min(MAX_I32, Math.max(0, Number.parseInt(searchParams.get("offset") ?? "0", 10) || 0));
}

/**
 * The revision that names the commit with the full ID `commitId` and nothing else. A plain ID
 * would name a bookmark or tag of that name first, as jj resolves symbols.
 */
export function commitRev(commitId: string): string {
  return `commit_id(${commitId})`;
}

/** The URL of the bytes of `file` (a `/`-separated path) in the commit `commitId`. */
export function rawHref(path: string, commitId: string, file: string): string {
  return href("/api/v1/projects/[...rest]", {
    rest: [...path.split("/"), "raw", commitRev(commitId), ...file.split("/")],
  });
}

/** The URL of the page of the release `tag`. */
export function releaseHref(path: string, tag: string): string {
  return projectHref(path, "/releases/[...tag]", { tag: tag.split("/") });
}

/** The URL of the file `name` of the release `tag`. */
export function releaseDownloadHref(path: string, tag: string, name: string): string {
  return href("/api/v1/projects/[...rest]", { rest: [...path.split("/"), "releases", tag, name] });
}

/** The URL of the project's Nix binary cache, a substituter in nix.conf. */
export function projectCacheHref(path: string): string {
  return href("/api/v1/projects/[...rest]", { rest: [...path.split("/"), "nix-cache"] });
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

/**
 * Whether `text` is one jj symbol, such as `v0.4.1`, `main@origin`, or `feat/x`, that a range or
 * a suggestion may use as it is. A trailing `-` or `+` would be an operator, and `..` a range.
 */
export function isBareSymbol(text: string): boolean {
  return /^[\w@](?:[\w./@+-]*[\w@])?$/.test(text) && !text.includes("..");
}

/**
 * Whether `text` can stand on a side of a `..` range without parentheses: a bare symbol, or a
 * call without arguments such as `trunk()`.
 */
export function isRangeOperand(text: string): boolean {
  return isBareSymbol(text) || /^[A-Za-z_]\w*\(\)$/.test(text);
}

/** What a revset field suggests of `refs`: the names of its bookmarks and tags, and the default bookmark. */
export function revsetRefs(refs: ProjectRefs | null): RevsetRefs | null {
  if (!refs) return null;
  return {
    bookmarks: refs.bookmarks.map((ref) => ref.name),
    tags: refs.tags.map((ref) => ref.name),
    trunk: refs.defaultBookmark,
  };
}

/**
 * The sides of `revset` when it is one range `from..to` whose sides are each a range operand or
 * one parenthesized revset, such as `v0.4.1..trunk()` or `(trunk()-)..main`; else `null`. A
 * parenthesized side comes without its parentheses: `trunk()-`.
 */
export function rangeSides(revset: string): { from: string; to: string } | null {
  const parts = revset.split("..");
  if (parts.length !== 2) return null;
  const [from, to] = parts.map(rangeSide) as [string | null, string | null];
  return from && to ? { from, to } : null;
}

/** A side of a range: a range operand as it is, or the revset inside parentheses whose first `(` closes at the end. */
function rangeSide(text: string): string | null {
  const side = text.trim();
  if (isRangeOperand(side)) return side;
  if (side.length < 3 || !side.startsWith("(") || !side.endsWith(")")) return null;
  let depth = 0;
  for (let i = 0; i < side.length; i++) {
    if (side[i] === "(") depth++;
    else if (side[i] === ")") depth--;
    if (depth === 0 && i < side.length - 1) return null;
  }
  return depth === 0 ? side.slice(1, -1).trim() || null : null;
}

/**
 * Resolves the relative URL `target` of a document at `file` against its directory, as a
 * `/`-separated repository path, or `null` when it climbs above the root or has a malformed
 * escape. A query or fragment is dropped.
 */
export function resolveRepoPath(file: string, target: string): string | null {
  const clean = target.replace(/[?#].*$/, "");
  const parts = clean.startsWith("/") ? [] : file.split("/").slice(0, -1);
  for (const part of clean.split("/")) {
    if (part === "" || part === ".") continue;
    if (part === "..") {
      if (parts.length === 0) return null;
      parts.pop();
    } else {
      try {
        parts.push(decodeURIComponent(part));
      } catch {
        return null;
      }
    }
  }
  return parts.join("/");
}
