import { href } from "$routes";

/**
 * The sections of a project page. A project lives at `/{owner}/{project}`, which is its overview,
 * and each other section at `/{owner}/{project}/{section}[/…]`.
 */
export const PROJECT_SECTIONS = [
  "overview",
  "issues",
  "files",
  "commits",
  "proposals",
  "flake",
  "releases",
  "settings",
] as const;

export type ProjectSection = (typeof PROJECT_SECTIONS)[number];

function isSection(value: string | undefined): value is ProjectSection {
  return (PROJECT_SECTIONS as readonly (string | undefined)[]).includes(value);
}

/** The project path `owner/project` of the params of a project route. */
export function projectPath(params: { readonly owner: string; readonly project: string }): string {
  return `${params.owner}/${params.project}`;
}

/** Whether the page route `routeId` is a project page, whose layout gives it the project shell. */
export function isProjectRoute(routeId: string | null): boolean {
  return routeId === "/[owner]/[project]" || routeId === "/[owner]/[project]/[...rest]";
}

/**
 * The section of the project page at `pathname`, or `null` when it names none: an unknown
 * section, or `overview`, whose page is the bare project path.
 */
export function projectSection(pathname: string): ProjectSection | null {
  const section = pathname.split("/")[3];
  if (section === undefined) return "overview";
  return isSection(section) && section !== "overview" ? section : null;
}

/** The URL of `section` of the project at `path` (`owner/project`), with `rest` as further segments. */
export function projectHref(
  path: string,
  section: ProjectSection = "overview",
  ...rest: string[]
): string {
  const [owner = "", project = ""] = path.split("/");
  return section === "overview"
    ? href("/[owner]/[project]", { owner, project })
    : href("/[owner]/[project]/[...rest]", { owner, project, rest: [section, ...rest] });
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
