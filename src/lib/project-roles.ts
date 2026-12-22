import type { ProjectRole } from "$/enums";

/** What each project role is called, for one person who has it. */
export const roleNames: Record<ProjectRole, string> = {
  admin: "Admin",
  maintainer: "Maintainer",
  contributor: "Contributor",
};
