/** The site pages the shell links to, in one place. */
export const siteLinks = {
  /** Your projects: the home page, where each back arrow leads. */
  home: "/",
  proposals: "/proposals",
  assignedIssues: "/issues",
  settings: "/settings",
  keys: "/settings/keys",
  sessions: "/settings/sessions",
  inviteContributors: "/admin/invites",
  newRepository: "/new",
  profile: (username: string) => `/@${username}`,
} as const;
