/** The site pages the shell links to, in one place. */
export const siteLinks = {
  /** Your projects: the home page, where each project's kennel mark leads. */
  home: "/",
  proposals: "/proposals",
  assignedIssues: "/issues",
  settings: "/settings",
  keys: "/settings#api-tokens",
  sessions: "/settings#browser-sessions",
  inviteContributors: "/admin/invites",
  newRepository: "/new",
  profile: (username: string) => `/@${username}`,
} as const;
