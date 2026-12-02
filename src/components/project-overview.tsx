import { projectReadme } from "$/reads";
import { Markdown } from "@/components/markdown";
import { CommitLine } from "@/components/project-files";
import { Card } from "@/components/ui/card";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { projectHref, rawHref, resolveRepoPath } from "@/lib/project-route";

/**
 * The overview of the project at `path`: the README of its default bookmark. Its relative links
 * open in the Files section and its relative images load from the raw endpoint, both at the
 * README's commit.
 */
export async function ProjectOverview({ path }: { path: string }) {
  const readme = await projectReadme(path);
  if (readme === null) {
    return (
      <Empty className="border border-dashed border-border bg-card">
        <EmptyHeader>
          <EmptyTitle>No README</EmptyTitle>
          <EmptyDescription>
            Add a README.md to the default bookmark to introduce this project here.
          </EmptyDescription>
        </EmptyHeader>
      </Empty>
    );
  }
  const commitId = readme.commit.commitId;
  const resolveLink = (target: string) => {
    const file = resolveRepoPath(readme.path, target);
    return file === null ? null : projectHref(path, "files", commitId, ...file.split("/").filter(Boolean));
  };
  const resolveImage = (target: string) => {
    const file = resolveRepoPath(readme.path, target);
    return file ? rawHref(path, commitId, file) : null;
  };
  return (
    <div className="flex min-w-0 flex-col gap-3">
      <CommitLine commit={readme.commit} />
      <Card className="gap-0 p-0">
        <div className="border-b px-4 py-2 font-mono text-caption text-muted-foreground">{readme.path}</div>
        <div className="px-6 py-5">
          {readme.markdown ? (
            <Markdown text={readme.text} resolveLink={resolveLink} resolveImage={resolveImage} />
          ) : (
            <pre className="overflow-x-auto font-mono text-[13px]/[20px] whitespace-pre-wrap text-foreground">
              {readme.text}
            </pre>
          )}
          {readme.truncated && (
            <p className="mt-4 text-caption text-muted-foreground">
              The README is longer than the part shown here.{" "}
              <a href={rawHref(path, commitId, readme.path)} className="text-accent">
                Read all of it
              </a>
            </p>
          )}
        </div>
      </Card>
    </div>
  );
}
