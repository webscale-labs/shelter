import type { FlakeLock, NixInput } from "$/flake";
import {
  type CommitSummary,
  type FlakeView,
  type PathView,
  type ReadmeView,
  type RefSummary,
  browseFiles,
  flakeInfo,
  projectLog,
  projectReadme,
  projectRefs,
} from "$/reads";
import { refLabel } from "@/components/project-flake";
import { Markdown } from "@/components/markdown";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Card } from "@/components/ui/card";
import { ChangeId } from "@/components/ui/change-id";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import {
  commitHref,
  commitRev,
  compareHref,
  filesHref,
  projectHref,
  rawHref,
  resolveRepoPath,
} from "@/lib/project-route";
import { cn } from "@/lib/utils";

/** Root entries the Files card lists before "View all files". */
const FILES_SHOWN = 6;
/** Flake inputs the Flake card lists before "View flake.nix". */
const INPUTS_SHOWN = 6;

const LINK = "font-bold text-accent hover:text-accent-hover";

/**
 * The overview of the project at `path`: a notice of its conflicted bookmarks, if any, a bar with
 * its latest tag and its default bookmark (`trunk()`), the README of the default bookmark, and
 * summaries of its root directory and its flake. The README's relative links open in the Files
 * section and its relative images load from the raw endpoint, both at the README's commit.
 */
export async function ProjectOverview({ path }: { path: string }) {
  const [readme, refs, root, latestTagged, flake] = await Promise.all([
    projectReadme(path),
    projectRefs(path),
    browseFiles(path, null, ""),
    projectLog(path, "latest(tags())", null, 1),
    flakeInfo(path, null).catch((error: unknown) => (error instanceof Error ? error : new Error(String(error)))),
  ]);
  const conflicted = refs.bookmarks.filter((bookmark) => bookmark.conflicted);
  const release = latestRelease(refs.tags, latestTagged.commits[0]);
  // The root commit stands in for a default bookmark that does not exist yet; it has no parents.
  const trunk = root.commit.parents.length > 0 ? root.commit : null;
  return (
    <div className="flex min-w-0 flex-col gap-5">
      {conflicted.length > 0 && <ConflictedBookmarks path={path} bookmarks={conflicted} />}
      {(release || trunk) && <RepositoryState path={path} release={release} trunk={trunk} />}
      <div className="flex min-w-0 flex-col gap-4 xl:flex-row xl:items-start">
        <div className="min-w-0 flex-1">
          {readme === null ? (
            <Empty className="border border-dashed border-border bg-card">
              <EmptyHeader>
                <EmptyTitle>No README</EmptyTitle>
                <EmptyDescription>
                  Add a README.md to the default bookmark to introduce this project here.
                </EmptyDescription>
              </EmptyHeader>
            </Empty>
          ) : (
            <Readme path={path} readme={readme} />
          )}
        </div>
        <ProjectSummary path={path} root={root} flake={flake} />
      </div>
    </div>
  );
}

type Release = { tag: string; commit: CommitSummary };

/**
 * The tag of the latest tagged commit, as releases stand until Shelter has its own: the last by
 * name of the tags that point at it alone.
 */
function latestRelease(tags: RefSummary[], commit: CommitSummary | undefined): Release | null {
  if (!commit) return null;
  const tag = tags.filter((tag) => !tag.conflicted && tag.adds.includes(commit.commitId)).at(-1);
  return tag ? { tag: tag.name, commit } : null;
}

const relativeTime = new Intl.RelativeTimeFormat("en", { style: "narrow", numeric: "auto" });
const AGE_UNITS = [
  [31536000, "year"],
  [2592000, "month"],
  [604800, "week"],
  [86400, "day"],
  [3600, "hour"],
  [60, "minute"],
] as const;

/** When `timestamp` was, compactly: "12m ago", "3d ago". */
function Age({ timestamp, prefix }: { timestamp: string; prefix?: string }) {
  const date = new Date(timestamp);
  const seconds = Math.max(0, Math.floor((Date.now() - date.getTime()) / 1000));
  const unit = AGE_UNITS.find(([length]) => seconds >= length);
  const text = unit ? relativeTime.format(-Math.floor(seconds / unit[0]), unit[1]) : "just now";
  return (
    <time dateTime={timestamp} title={date.toLocaleString()} suppressHydrationWarning>
      {prefix ? `${prefix} ${text}` : text}
    </time>
  );
}

function firstLine(commit: CommitSummary): string {
  return commit.description.split("\n")[0] || "(no description set)";
}

/**
 * The latest release and the default bookmark. A phone stacks each as a label over its commit;
 * a tablet lines both up in shared columns; a desktop sets them side by side in one row.
 */
function RepositoryState({
  path,
  release,
  trunk,
}: {
  path: string;
  release: Release | null;
  trunk: CommitSummary | null;
}) {
  const whatsNew = (tag: string) => {
    const exact = `tags(exact:${JSON.stringify(tag)})`;
    const revset = `::${exact} ~ ::(tags() ~ ${exact})`;
    return `${projectHref(path, "/commits")}?${new URLSearchParams({ revset })}`;
  };
  return (
    <section
      aria-label="Repository state"
      className={cn(
        "flex flex-col divide-y divide-border rounded-md bg-muted text-caption",
        "md:grid md:grid-cols-[max-content_minmax(0,1fr)_max-content] md:gap-x-6 md:divide-y-0 md:py-1.5",
        "xl:flex xl:flex-row xl:items-center xl:gap-0 xl:py-0",
      )}
    >
      {release && (
        <StateRow
          label="latest release"
          main={
            <>
              <span className="shrink-0 font-bold text-foreground">{release.tag}</span>
              <span title={release.commit.description} className="min-w-0 truncate text-foreground">
                {firstLine(release.commit)}
              </span>
            </>
          }
          meta={
            <>
              <span className="text-muted-foreground max-md:hidden">
                <Age timestamp={release.commit.committer.timestamp} />
              </span>
              <a href={whatsNew(release.tag)} className={LINK}>
                What’s new →
              </a>
              {trunk && trunk.commitId !== release.commit.commitId && (
                <a
                  href={compareHref(path, {
                    from: release.tag,
                    to: "trunk()",
                    fromId: release.commit.commitId,
                    toId: trunk.commitId,
                  })}
                  className={LINK}
                >
                  Compare with trunk →
                </a>
              )}
            </>
          }
        />
      )}
      {release && trunk && <div aria-hidden className="hidden h-6 w-px shrink-0 bg-border xl:block" />}
      {trunk && (
        <StateRow
          label="trunk"
          main={
            <>
              <ChangeId id={trunk.changeId} prefixLength={trunk.changePrefixLen} className="shrink-0 text-caption" />
              <a
                href={commitHref(path, trunk.commitId)}
                title={trunk.description}
                className="min-w-0 truncate text-foreground hover:underline"
              >
                {firstLine(trunk)}
              </a>
            </>
          }
          meta={
            <span className="text-muted-foreground max-md:hidden">
              <Age timestamp={trunk.committer.timestamp} prefix="updated" />
            </span>
          }
        />
      )}
    </section>
  );
}

function StateRow({ label, main, meta }: { label: string; main: React.ReactNode; meta: React.ReactNode }) {
  return (
    <div
      className={cn(
        "grid min-w-0 grid-cols-[minmax(0,1fr)_auto] items-center gap-x-3 gap-y-0.5 px-3 py-2.5",
        "md:col-span-full md:grid-cols-subgrid md:px-4 md:py-1.5",
        "xl:flex xl:flex-1 xl:gap-2.5 xl:py-3",
      )}
    >
      <span className="col-start-1 row-start-1 font-bold whitespace-nowrap text-muted-foreground">{label}</span>
      <span className="col-span-2 row-start-2 flex min-w-0 items-baseline gap-2.5 md:col-span-1 md:col-start-2 md:row-start-1 xl:flex-1">
        {main}
      </span>
      <span className="col-start-2 row-start-1 flex items-center justify-end gap-2.5 whitespace-nowrap md:col-start-3">
        {meta}
      </span>
    </div>
  );
}

function Readme({ path, readme }: { path: string; readme: ReadmeView }) {
  const commitId = readme.commit.commitId;
  const resolveLink = (target: string) => {
    const file = resolveRepoPath(readme.path, target);
    return file === null ? null : filesHref(path, commitRev(commitId), file);
  };
  const resolveImage = (target: string) => {
    const file = resolveRepoPath(readme.path, target);
    return file ? rawHref(path, commitId, file) : null;
  };
  return (
    <Card className="gap-3.5 p-4 md:p-6">
      <a
        href={filesHref(path, commitRev(commitId), readme.path)}
        className="w-fit text-caption font-bold text-muted-foreground hover:text-foreground"
      >
        {readme.path}
      </a>
      {readme.markdown ? (
        <Markdown text={readme.text} resolveLink={resolveLink} resolveImage={resolveImage} />
      ) : (
        <pre className="overflow-x-auto font-mono text-[13px]/[20px] whitespace-pre-wrap text-foreground">
          {readme.text}
        </pre>
      )}
      {readme.truncated && (
        <p className="text-caption text-muted-foreground">
          The README is longer than the part shown here.{" "}
          <a href={rawHref(path, commitId, readme.path)} className="text-accent">
            Read all of it
          </a>
        </p>
      )}
    </Card>
  );
}

/**
 * The root directory and the flake of the default bookmark: a column beside the README on a
 * desktop, two cards below it on a tablet, and one row each on a phone.
 */
function ProjectSummary({ path, root, flake }: { path: string; root: PathView; flake: FlakeView | Error | null }) {
  const entries = root.entries ?? [];
  const inputs = flake instanceof Error || flake === null ? [] : flakeInputs(flake.nix?.inputs ?? [], flake.lock);
  const more = entries.length - 3 + (root.entriesTruncated ? 1 : 0);
  return (
    <>
      <Card className="gap-0 p-0 md:hidden">
        <SummaryRow
          href={projectHref(path, "/files")}
          title="Files"
          detail={
            entries.length === 0
              ? "empty"
              : [...entries.slice(0, 3).map(entryLabel), ...(more > 0 ? [`${more}${root.entriesTruncated ? "+" : ""} more`] : [])].join(" · ")
          }
        />
        {flake !== null && (
          <SummaryRow
            href={projectHref(path, "/flake")}
            title="Flake"
            detail={
              flake instanceof Error ? "couldn’t be read" : `${inputs.length} ${inputs.length === 1 ? "input" : "inputs"}`
            }
          />
        )}
      </Card>
      <aside
        aria-label="Project summary"
        className="grid min-w-0 gap-2.5 max-md:hidden md:grid-cols-2 md:items-start xl:w-75 xl:shrink-0 xl:grid-cols-1"
      >
        <Card className="gap-1.75">
          <h2 className="text-label font-bold text-foreground">Files</h2>
          {entries.length === 0 ? (
            <p className="text-caption text-muted-foreground">The default bookmark has no files yet.</p>
          ) : (
            <ul className="flex flex-col gap-1.75 font-mono text-caption">
              {entries.slice(0, FILES_SHOWN).map((entry) => (
                <li key={entry.name} className="min-w-0 truncate">
                  <a
                    href={filesHref(path, root.rev, entry.name)}
                    className={cn(
                      "hover:underline",
                      entry.kind === "directory" ? "font-bold" : "",
                      entry.kind === "conflict" ? "text-conflict" : "text-foreground",
                    )}
                  >
                    {entryLabel(entry)}
                  </a>
                </li>
              ))}
            </ul>
          )}
          <a href={projectHref(path, "/files")} className={cn("w-fit text-caption", LINK)}>
            View all files →
          </a>
        </Card>
        {flake !== null && (
          <Card className="gap-1.75">
            <h2 className="text-label font-bold text-foreground">Flake</h2>
            {flake instanceof Error ? (
              <p className="text-caption text-muted-foreground">{flake.message}</p>
            ) : (
              <FlakeSummary flake={flake} inputs={inputs} />
            )}
            <a href={projectHref(path, "/flake")} className={cn("w-fit text-caption", LINK)}>
              View flake.nix →
            </a>
          </Card>
        )}
      </aside>
    </>
  );
}

function entryLabel(entry: { name: string; kind: string }): string {
  return entry.kind === "directory" ? `${entry.name}/` : entry.name;
}

function SummaryRow({ href, title, detail }: { href: string; title: string; detail: string }) {
  return (
    <a
      href={href}
      className="flex min-w-0 items-baseline gap-2.5 border-border px-4 py-3.5 not-first:border-t hover:bg-secondary/50"
    >
      <span className="text-label font-bold text-foreground">{title}</span>
      <span className="min-w-0 flex-1 truncate text-caption text-muted-foreground">{detail}</span>
      <span aria-hidden className="text-muted-foreground">
        ›
      </span>
    </a>
  );
}

type FlakeInputSummary = { name: string; source: string };

/**
 * The flake's inputs, those flake.nix declares and then those only its lock has, each with where
 * it comes from as far as it can be read without evaluation.
 */
function flakeInputs(declared: NixInput[], lock: FlakeLock | null): FlakeInputSummary[] {
  const nodes = new Map(lock?.nodes.map((node) => [node.key, node]));
  const locked = (lock && nodes.get(lock.root)?.inputs) ?? [];
  const names = declared.map((input) => input.name);
  for (const input of locked) if (!names.includes(input.name)) names.push(input.name);
  return names.map((name) => {
    const input = declared.find((item) => item.name === name);
    const lockInput = locked.find((item) => item.name === name);
    const node = lockInput?.node != null && lockInput.target != null ? nodes.get(lockInput.target) : undefined;
    const follows = input?.follows?.string ?? lockInput?.follows?.join("/");
    const source =
      input?.url?.string ??
      (node?.original ? refLabel(node.original) : null) ??
      (follows != null ? `follows ${follows || "self"}` : null) ??
      "computed";
    return { name, source };
  });
}

function FlakeSummary({ flake, inputs }: { flake: FlakeView; inputs: FlakeInputSummary[] }) {
  const description = flake.nix?.description?.string;
  return (
    <>
      {description && <p className="text-caption text-muted-foreground">{description}</p>}
      {flake.problems.length > 0 && (
        <p className="text-caption text-warning">
          {flake.problems.length === 1 ? "A problem" : `${flake.problems.length} problems`} reading the flake
        </p>
      )}
      {inputs.length === 0 ? (
        <p className="text-caption text-muted-foreground">No inputs</p>
      ) : (
        <dl className="grid grid-cols-[5.75rem_minmax(0,1fr)] gap-x-2 gap-y-1.75 text-caption">
          {inputs.slice(0, INPUTS_SHOWN).map((input) => (
            <div key={input.name} className="contents">
              <dt className="truncate text-muted-foreground">{input.name}</dt>
              <dd title={input.source} className="truncate font-mono text-foreground">
                {input.source}
              </dd>
            </div>
          ))}
        </dl>
      )}
      {inputs.length > INPUTS_SHOWN && (
        <p className="text-caption text-muted-foreground">and {inputs.length - INPUTS_SHOWN} more inputs</p>
      )}
    </>
  );
}

/** Bookmarks whose targets conflict, each linking to the log of its targets. */
function ConflictedBookmarks({ path, bookmarks }: { path: string; bookmarks: RefSummary[] }) {
  const logHref = (name: string) =>
    `${projectHref(path, "/commits")}?${new URLSearchParams({ revset: `bookmarks(exact:${JSON.stringify(name)})` })}`;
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
