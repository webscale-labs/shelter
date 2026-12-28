import { visitorUser } from "$/auth";
import { type CommitEffects, commitEffects } from "$/ci_effects";
import {
  type CommitSummary,
  type FlakeView,
  type PathView,
  type ReadmeView,
  type RefSummary,
  browseFiles,
  flakeInfo,
  projectReadme,
  projectRefs,
} from "$/reads";
import { type ReleaseView, latestRelease } from "$/releases";
import { WithAccount } from "@/components/shell/visiting";
import { EffectBadge } from "@/components/ci/effect-badge";
import { EmptyState } from "@/components/empty-state";
import { OverviewNixQuickUse } from "@/components/project-nix-quick";
import { type Failed, settle } from "@/components/problem";
import { Markdown } from "@/components/markdown";
import { ACCENT_LINK } from "@/components/text-links";
import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Card } from "@/components/ui/card";
import { ChangeId } from "@/components/ui/change-id";
import { type FlakeInput, flakeInputs, refLabel } from "@/lib/flake";
import { tackInputs, tackSourceLabel } from "@/lib/tack";
import { firstLine, plural } from "@/lib/format";
import {
  changeHref,
  codeHref,
  commitRev,
  compareHref,
  projectHref,
  rawHref,
  releaseHref,
  resolveRepoPath,
  withSearch,
} from "@/lib/project-route";
import { cn } from "@/lib/utils";

const FILES_SHOWN = 6;
const INPUTS_SHOWN = 6;

/**
 * The overview of the project at `path`: a notice of its conflicted bookmarks, if any, a bar with
 * its latest release and its default bookmark (`trunk()`), the README of the default bookmark, and
 * summaries of its root directory and its flake. The README's relative links open in the Code
 * section and its relative images load from the raw endpoint, both at the README's commit.
 */
export async function ProjectOverview({ path }: { path: string }) {
  const [readme, refs, root, release, flake] = await Promise.all([
    projectReadme(path),
    projectRefs(path),
    browseFiles(path, null, ""),
    latestRelease(path),
    settle(flakeInfo(path, null)),
  ]);
  const conflicted = refs.bookmarks.filter((bookmark) => bookmark.conflicted);
  // The root commit stands in for a default bookmark that does not exist yet; it has no parents.
  const trunk = root.commit.parents.length > 0 ? root.commit : null;
  const [effects] = trunk === null || (await visitorUser()) === null ? [] : await commitEffects(path, [trunk.commitId]);
  return (
    <div className="flex min-w-0 flex-col gap-5">
      {conflicted.length > 0 && <ConflictedBookmarks path={path} bookmarks={conflicted} />}
      {(release || trunk) && <RepositoryState path={path} release={release} trunk={trunk} effects={effects} />}
      <div className="flex min-w-0 flex-col gap-4 xl:flex-row xl:items-start">
        <div className="min-w-0 flex-1">
          {readme === null ? (
            <EmptyState title="No README">Add a README.md to the default bookmark to introduce this project here.</EmptyState>
          ) : (
            <Readme path={path} readme={readme} />
          )}
        </div>
        <ProjectSummary path={path} root={root} flake={flake} />
      </div>
    </div>
  );
}

/**
 * The latest release and the default bookmark. A phone stacks each as a label over its commit;
 * a tablet lines both up in shared columns; a desktop sets them side by side in one row.
 */
function RepositoryState({
  path,
  release,
  trunk,
  effects,
}: {
  path: string;
  release: ReleaseView | null;
  trunk: CommitSummary | null;
  /** How the effects of trunk's commit went. */
  effects: CommitEffects | undefined;
}) {
  const releaseCommit = release?.commit;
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
              <span title={release.title} className="min-w-0 truncate text-foreground">
                {release.title}
              </span>
            </>
          }
          meta={
            <>
              {release.publishedAt && (
                <Time value={release.publishedAt} format="narrow" className="text-muted-foreground max-md:hidden" />
              )}
              <a href={releaseHref(path, release.tag)} className={ACCENT_LINK}>
                What’s new →
              </a>
              {trunk && releaseCommit && trunk.commitId !== releaseCommit.commitId && (
                <WithAccount>
                  <a
                    href={compareHref(path, {
                      from: release.tag,
                      to: "trunk()",
                      fromId: releaseCommit.commitId,
                      toId: trunk.commitId,
                    })}
                    className={ACCENT_LINK}
                  >
                    Compare with trunk →
                  </a>
                </WithAccount>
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
                href={changeHref(path, trunk.commitId)}
                title={trunk.description}
                className="min-w-0 truncate text-foreground hover:underline"
              >
                {firstLine(trunk)}
              </a>
            </>
          }
          meta={
            <>
              <EffectBadge effects={effects} />
              <Time value={trunk.committer.timestamp} format="narrow" prefix="updated" className="text-muted-foreground max-md:hidden" />
            </>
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
    return file === null ? null : codeHref(path, commitRev(commitId), file);
  };
  const resolveImage = (target: string) => {
    const file = resolveRepoPath(readme.path, target);
    return file ? rawHref(path, commitId, file) : null;
  };
  return (
    <Card className="gap-3.5 p-4 md:p-6">
      <a
        href={codeHref(path, commitRev(commitId), readme.path)}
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
function ProjectSummary({ path, root, flake }: { path: string; root: PathView; flake: FlakeView | Failed | null }) {
  const entries = root.entries ?? [];
  /** The pinset of a project that has no flake. */
  const tack = flake !== null && !("failed" in flake) && flake.nix === null && flake.lock === null ? flake.tack : null;
  const inputs =
    flake === null || "failed" in flake
      ? []
      : tack !== null
        ? tackInputs(tack).map((pin) => ({ name: pin.name, source: tackSourceLabel(pin) }))
        : flakeInputs(flake.nix?.inputs ?? [], flake.lock).map((input) => ({ name: input.name, source: inputSource(input) }));
  const more = entries.length - 3 + (root.entriesTruncated ? 1 : 0);
  const nixLabel = tack !== null ? "Tack" : "Flake";
  const nixFile = tack !== null ? ".tack/pins.toml" : "flake.nix";
  // Visitors read the file itself: the Flake page needs an account.
  const nixFileHref = codeHref(path, "trunk()", nixFile);
  const nixDetail =
    flake !== null && "failed" in flake ? "couldn’t be read" : `${inputs.length} ${plural(inputs.length, "input")}`;
  return (
    <>
      <Card className="gap-0 p-0 md:hidden">
        <SummaryRow
          href={projectHref(path, "/code")}
          title="Files"
          detail={
            entries.length === 0
              ? "empty"
              : [...entries.slice(0, 3).map(entryLabel), ...(more > 0 ? [`${more}${root.entriesTruncated ? "+" : ""} more`] : [])].join(" · ")
          }
        />
        {flake !== null && (
          <WithAccount otherwise={<SummaryRow className="border-t" href={nixFileHref} title={nixLabel} detail={nixDetail} />}>
            <SummaryRow className="border-t" href={projectHref(path, "/flake")} title={nixLabel} detail={nixDetail} />
          </WithAccount>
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
                    href={codeHref(path, root.rev, entry.name)}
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
          <a href={projectHref(path, "/code")} className={cn("w-fit text-caption", ACCENT_LINK)}>
            View all files →
          </a>
        </Card>
        {flake !== null && (
          <Card className="gap-1.75">
            <h2 className="text-label font-bold text-foreground">{nixLabel}</h2>
            {"failed" in flake ? (
              <p className="text-caption text-muted-foreground">{flake.failed}</p>
            ) : (
              <>
                <FlakeSummary flake={flake} inputs={inputs} />
                {(flake.nix !== null || flake.tack !== null) && (
                  <OverviewNixQuickUse
                    path={path}
                    commit={flake.commit.commitId}
                    hasFlake={flake.nix !== null}
                    buildCount={flake.cacheSummary.buildCount}
                    buildsBytes={flake.cacheSummary.buildsBytes}
                  />
                )}
              </>
            )}
            <WithAccount
              otherwise={
                <a href={nixFileHref} className={cn("w-fit text-caption", ACCENT_LINK)}>
                  View {nixFile} →
                </a>
              }
            >
              <a href={projectHref(path, "/flake")} className={cn("w-fit text-caption", ACCENT_LINK)}>
                View {nixFile} →
              </a>
            </WithAccount>
          </Card>
        )}
      </aside>
    </>
  );
}

function entryLabel(entry: { name: string; kind: string }): string {
  return entry.kind === "directory" ? `${entry.name}/` : entry.name;
}

function SummaryRow({ href, title, detail, className }: { href: string; title: string; detail: string; className?: string }) {
  return (
    <a
      href={href}
      className={cn("flex min-w-0 items-baseline gap-2.5 border-border px-4 py-3.5 hover:bg-secondary/50", className)}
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

/** Where a flake input comes from, as far as it can be read without evaluation. */
function inputSource({ declared, locked, node }: FlakeInput): string {
  const follows = declared?.follows?.string ?? locked?.follows?.join("/");
  return (
    declared?.url?.string ??
    (node?.original ? refLabel(node.original) : null) ??
    (follows != null ? `follows ${follows || "self"}` : null) ??
    "computed"
  );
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
        <p className="text-caption text-muted-foreground">and {inputs.length - INPUTS_SHOWN} more {plural(inputs.length - INPUTS_SHOWN, "input")}</p>
      )}
    </>
  );
}

/** Bookmarks whose targets conflict, each linking to the Changes rail with the log of its targets. */
function ConflictedBookmarks({ path, bookmarks }: { path: string; bookmarks: RefSummary[] }) {
  const logHref = (name: string) =>
    withSearch(projectHref(path, "/code"), new URLSearchParams({ revset: `bookmarks(exact:${JSON.stringify(name)})` }));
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
