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
