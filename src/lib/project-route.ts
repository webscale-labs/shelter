import { href, type HrefValues, type Routes } from "$routes";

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
const SECTIONS = ["issues", "files", "commits", "proposals", "flake", "releases", "settings"] as const;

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

/** The URL of `file` (a `/`-separated path, `""` for the root) of the revision `rev` in the Files section. */
export function filesHref(path: string, rev: string, file = ""): string {
  const parts = file.split("/").filter(Boolean);
  return parts.length > 0
    ? projectHref(path, "/files/[rev]/[...file]", { rev, file: parts })
    : projectHref(path, "/files/[rev]", { rev });
}

/** The URL of the commit `commitId` in the Commits section. */
export function commitHref(path: string, commitId: string): string {
  return projectHref(path, "/commits/[...rev]", { rev: [commitRev(commitId)] });
}

/** The issue or proposal number in the route param `value`, or `null` when it is not one. */
export function scopedNumber(value: string): number | null {
  const number = Number(value);
  return /^[1-9][0-9]*$/.test(value) && number <= 2147483647 ? number : null;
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
