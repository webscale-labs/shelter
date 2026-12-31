export const siteLinks = {
  /** Your projects: the home page, where each project's kennel mark leads. */
  home: "/",
  proposals: "/proposals",
  assignedIssues: "/issues",
  settings: "/settings",
  keys: "/settings#api-tokens",
  sessions: "/settings#browser-sessions",
  pausedTokens: "/settings#paused-tokens",
  backups: "/settings#backups",
  ciRunners: "/settings#ci-runners",
  inviteContributors: "/admin/invites",
  newRepository: "/new",
  profile: (username: string) => `/@${username}`,
} as const;

/** The sign-in page, which leads back to the page at `pathname` with `search`. */
export function signInHref(pathname: string, search?: { toString(): string }): string {
  const query = search?.toString();
  return `/sign-in?${new URLSearchParams({ next: query ? `${pathname}?${query}` : pathname })}`;
}
