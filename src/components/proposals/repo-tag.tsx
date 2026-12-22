import type { ProposalRepo } from "$/proposals/dto";
import { Badge } from "@/components/ui/badge";
import { subprojectSlug } from "@/lib/project-route";

/** How each repository of a project reads: the filter of the proposal list, and the tag of a proposal. */
export const REPO_LABELS: Record<ProposalRepo, string> = { code: "Code", wiki: "Wiki" };

/** The repositories, in the order of the filter. */
export const REPOS = Object.keys(REPO_LABELS) as ProposalRepo[];

/** The repository at the project path `path`, as `ProposalSummary.repo` names it. */
export function repoOf(path: string): ProposalRepo {
  return REPOS.find((repo) => repo === subprojectSlug(path)) ?? "code";
}

/** The tag that says which subproject a proposal belongs to; nothing for the project's own repository. */
export function RepoTag({ repo }: { repo: ProposalRepo }) {
  if (repo === "code") return null;
  return <Badge size="sm" tone="outline">{REPO_LABELS[repo]}</Badge>;
}
