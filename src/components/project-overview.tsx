import { projectReadme, projectRefs, type RefSummary } from "$/reads";
import { Markdown } from "@/components/markdown";
import { CommitLine } from "@/components/project-files";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Card } from "@/components/ui/card";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { commitRev, projectHref, rawHref, resolveRepoPath } from "@/lib/project-route";

/**
 * The overview of the project at `path`: a notice of its conflicted bookmarks, if any, and the
 * README of its default bookmark. Its relative links open in the Files section and its relative
 * images load from the raw endpoint, both at the README's commit.
 */
export async function ProjectOverview({ path }: { path: string }) {
  const [readme, refs] = await Promise.all([projectReadme(path), projectRefs(path)]);
  const conflicted = refs.bookmarks.filter((bookmark) => bookmark.conflicted);
  const notice = conflicted.length > 0 && <ConflictedBookmarks path={path} bookmarks={conflicted} />;
  if (readme === null) {
    return (
      <div className="flex min-w-0 flex-col gap-3">
        {notice}
        <Empty className="border border-dashed border-border bg-card">
          <EmptyHeader>
            <EmptyTitle>No README</EmptyTitle>
            <EmptyDescription>
              Add a README.md to the default bookmark to introduce this project here.
            </EmptyDescription>
          </EmptyHeader>
        </Empty>
      </div>
    );
  }
  const commitId = readme.commit.commitId;
  const resolveLink = (target: string) => {
    const file = resolveRepoPath(readme.path, target);
    return file === null ? null : projectHref(path, "files", commitRev(commitId), ...file.split("/").filter(Boolean));
  };
  const resolveImage = (target: string) => {
    const file = resolveRepoPath(readme.path, target);
    return file ? rawHref(path, commitId, file) : null;
  };
  return (
    <div className="flex min-w-0 flex-col gap-3">
      {notice}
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

/** Bookmarks whose targets conflict, each linking to the log of its targets. */
function ConflictedBookmarks({ path, bookmarks }: { path: string; bookmarks: RefSummary[] }) {
  const logHref = (name: string) =>
    `${projectHref(path, "commits")}?${new URLSearchParams({ revset: `bookmarks(exact:${JSON.stringify(name)})` })}`;
  return (
    <Alert tone="warning">
      <AlertTitle>{bookmarks.length === 1 ? "A bookmark is conflicted" : "Some bookmarks are conflicted"}</AlertTitle>
      <AlertDescription>
        <ul className="flex flex-wrap gap-x-4 gap-y-1">
          {bookmarks.map((bookmark) => (
            <li key={bookmark.name}>
              <a href={logHref(bookmark.name)} className="font-mono text-accent">
                {bookmark.name}
              </a>{" "}
              <span className="text-muted-foreground">
                ({bookmark.adds.filter((add) => add !== null).length} targets)
              </span>
            </li>
          ))}
        </ul>
      </AlertDescription>
    </Alert>
  );
}
