import { href } from "$routes";

/**
 * The sections of a project page. A project lives at `/{path}`, which is its overview, and each
 * other section at `/{path}/-/{section}[/…]`. Project paths have a variable number of segments,
 * so the `-` segment ends the path, as in the `/api/shelter/v1/projects/{path}/-/{endpoint}` routes.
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

/**
 * Reads the project path and the section from the segments of the `[...rest]` route, or gives
 * `null` for an empty project path. The section is `null` when the URL names no section: a `-`
 * without a section, an unknown section, or `-/overview`, whose page is the bare project path.
 */
export function parseProjectRoute(
  rest: readonly string[],
): { path: string; section: ProjectSection | null } | null {
  const separator = rest.indexOf("-");
  const segments = separator === -1 ? rest : rest.slice(0, separator);
  if (segments.length === 0) return null;
  const path = segments.join("/");
  if (separator === -1) return { path, section: "overview" };

  const section = rest[separator + 1];
  return { path, section: isSection(section) && section !== "overview" ? section : null };
}

/** The URL of `section` of the project at `path`, with `rest` as further segments. */
export function projectHref(
  path: string,
  section: ProjectSection = "overview",
  ...rest: string[]
): string {
  const segments = path.split("/");
  return href("/[...rest]", {
    rest: section === "overview" ? segments : [...segments, "-", section, ...rest],
  });
}

/** The segments of a section URL after `/{path}/-/{section}`. */
export function sectionSegments(rest: readonly string[]): string[] {
  const separator = rest.indexOf("-");
  return separator === -1 ? [] : rest.slice(separator + 2);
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
    rest: [...path.split("/"), "-", "raw", commitRev(commitId), ...file.split("/")],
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
