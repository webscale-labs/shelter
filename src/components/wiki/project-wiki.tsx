import { Fragment, type ReactNode } from "react";
import PencilEdit02Icon from "@hugeicons/core-free-icons/PencilEdit02Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { visitorUser } from "$/auth";
import { projectLiveStamp } from "$/live";
import { type CommitSummary, type FileView, conflictFile } from "$/reads";
import {
  type ShownVersion,
  type ShownWiki,
  type WikiPage,
  type WikiPageEntry,
  type WikiView,
  wikiLinks,
  wikiPage,
} from "$/wiki";

import { EmptyState } from "@/components/empty-state";
import { LiveRefresh } from "@/components/live-refresh";
import { Problem, settle } from "@/components/problem";
import { SearchArea } from "@/components/shell/command-palette";
import { WithAccount } from "@/components/shell/visiting";
import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import {
  Breadcrumb,
  BreadcrumbItem,
  BreadcrumbLink,
  BreadcrumbList,
  BreadcrumbPage,
  BreadcrumbSeparator,
} from "@/components/ui/breadcrumb";
import { Button } from "@/components/ui/button";
import { ConflictView } from "@/components/ui/conflict-view";
import { TypographyH1, TypographyLink } from "@/components/ui/typography";
import { toConflictFile } from "@/lib/conflicts";
import { commitAuthor, firstLine, formatSize, shortId } from "@/lib/format";
import { readMarkdown } from "@/lib/markdown";
import {
  LATEST_WIKI,
  changeHref,
  codeHref,
  commitRev,
  compareHref,
  projectHref,
  rawHref,
  releaseHref,
  releaseWikiVersion,
  wikiEditHref,
  wikiHref,
} from "@/lib/project-route";

import { AddPage } from "./add-page";
import { PageTree, type TreeNode } from "./page-tree";
import { FirstPageCommands, SetUpWiki } from "./set-up-wiki";
import { versionLabel } from "./version-label";
import { VersionSelector } from "./version-selector";
import { WikiDocument, labelOf, linkTargets, pageTitle } from "./wiki-document";
import { WIKI_PAGE_ID, WikiArrival } from "./wiki-frame";
import { WikiSearchField, WikiSearchPane } from "./wiki-search";

/**
 * The Wiki section: the page `page` (its address, `""` for the home page) of the wiki of the
 * project at `path` in `version` (`null` for the latest), beside the page tree and the version
 * selector. Without a wiki, or with one without pages, it offers a maintainer to set it up. It
 * refreshes when the wiki or a release changes.
 */
export async function ProjectWiki({ path, version, page }: { path: string; version: string | null; page: string }) {
  // A visitor's page doesn't refresh by itself: each one would hold a connection.
  const visiting = (await visitorUser()) === null;
  const [view, live] = await Promise.all([settle(wikiPage(path, version, page)), visiting ? null : projectLiveStamp.reactive(path)]);
  return (
    <>
      <SearchArea />
      {live && <LiveRefresh seed={live} />}
      {"failed" in view ? (
        <Problem message={view.failed} />
      ) : view.wiki === null ? (
        <NoWiki path={path} view={view} />
      ) : view.wiki.version.problem === "no_pages" && view.wiki.releases.every((release) => !release.hasVersion) ? (
        <NoPages path={path} view={view} wiki={view.wiki} />
      ) : (
        <Wiki path={path} view={view} wiki={view.wiki} asked={page} />
      )}
    </>
  );
}

function NoWiki({ path, view }: { path: string; view: WikiView }) {
  if (!view.canMaintain) {
    return <EmptyState title="This project has no wiki">Its maintainers can set one up.</EmptyState>;
  }
  return (
    <EmptyState title="No wiki yet" action={<SetUpWiki path={path} label="Set up wiki" />}>
      The wiki is a repository of its own, <span className="font-mono wrap-anywhere">{path}+wiki</span>, with a Markdown
      file for each page. Everyone who can read this project can read it and propose changes to it.
      {!view.webCommits && " This project needs the signature of a user on each change, so you push the first page yourself."}
    </EmptyState>
  );
}

/** A wiki whose trunk doesn't exist, because nobody pushed to it or its first commit failed. */
function NoPages({ path, view, wiki }: { path: string; view: WikiView; wiki: ShownWiki }) {
  if (!view.canMaintain) {
    return <EmptyState title="The wiki has no pages yet">Pages show here once a maintainer has added the first one.</EmptyState>;
  }
  if (!view.webCommits) {
    return (
      <EmptyState title="The wiki has no pages yet" action={<FirstPageCommands path={wiki.path} bookmark={wiki.defaultBookmark} />}>
        This project needs the signature of a user on each change, so a project admin pushes the first page.
      </EmptyState>
    );
  }
  return (
    <EmptyState title="The wiki has no pages yet" action={<SetUpWiki path={path} label="Add the first page" />}>
      The first page is <span className="font-mono">README.md</span>, the home page of the wiki.
    </EmptyState>
  );
}

function Wiki({ path, view, wiki, asked }: { path: string; view: WikiView; wiki: ShownWiki; asked: string }) {
  const { version, page } = wiki;
  const current = page?.path ?? asked;
  const label = versionLabel(version);
  const trunkForLatest = version.requested === LATEST_WIKI && version.kind === "trunk" && version.releaseWithout === null;
  return (
    <div className="flex min-w-0 flex-col gap-4 md:flex-row md:items-start md:gap-8 xl:gap-10">
      <WikiArrival view={JSON.stringify([version.requested, current])} current={current} />
      <div className="flex min-w-0 flex-col gap-3 md:sticky md:top-3 md:max-h-[calc(100dvh-2.75rem)] md:w-56 md:shrink-0 xl:max-h-[calc(100dvh-3.25rem)] xl:w-62">
        <VersionSelector
          path={path}
          label={label}
          selected={trunkForLatest ? "trunk" : version.requested}
          page={current}
          releases={wiki.releases}
          moreReleases={wiki.moreReleases}
        />
        <VersionNote path={path} wiki={wiki} canMaintain={view.canMaintain} />
        {version.commit !== null && (
          <WithAccount>
            <WikiSearchField page={current} />
          </WithAccount>
        )}
        {wiki.pages.length > 0 && (
          <PageTree
            path={path}
            version={version.requested}
            current={current}
            nodes={treeOf(wiki.pages)}
            note={wiki.pagesTruncated ? `Showing ${wiki.pages.length} pages. The others open by their address.` : null}
          />
        )}
      </div>
      <WikiSearchPane path={path} version={version.requested} commit={version.commit?.commitId ?? ""} page={current}>
        <article id={WIKI_PAGE_ID} aria-label={pageTitle(current)} className="flex min-w-0 max-w-4xl flex-1 flex-col gap-4 outline-none">
          {version.commit === null || page === null ? (
            <VersionProblem path={path} view={view} wiki={wiki} page={asked} />
          ) : (
            <>
              {version.unreviewed && <Unreviewed wiki={wiki} commit={version.commit} />}
              <div className="flex min-w-0 flex-wrap items-center justify-between gap-x-4 gap-y-2">
                <PageBreadcrumb path={path} version={version.requested} page={current} file={page.state === "file"} />
                <WithAccount>
                  <PageActions path={path} version={version} page={page} />
                </WithAccount>
              </div>
              <Page path={path} wiki={wiki} page={page} commit={version.commit} editable={followsBookmark(version)} />
            </>
          )}
        </article>
      </WikiSearchPane>
    </div>
  );
}

/** What the shown version is, and why, if it isn't the one that `latest` promises. */
function VersionNote({ path, wiki, canMaintain }: { path: string; wiki: ShownWiki; canMaintain: boolean }) {
  const { version } = wiki;
  const { commit, bookmark, release } = version;
  return (
    <div className="flex min-w-0 flex-col gap-1 px-1 text-caption wrap-anywhere text-muted-foreground empty:hidden">
      {version.releaseWithout !== null && (
        <p>
          The latest release,{" "}
          <a href={releaseHref(path, version.releaseWithout)} className="text-accent">
            {version.releaseWithout}
          </a>
          , has no wiki version, so this is trunk.{canMaintain && " You can choose one there."}
        </p>
      )}
      {version.requested === LATEST_WIKI && version.kind === "trunk" && version.releaseWithout === null && (
        <p>There is no release yet, so this is trunk.</p>
      )}
      {commit !== null && (
        <p>
          {release !== null && bookmark !== null && bookmark !== release.tag ? (
            <>
              Follows <span className="font-mono">{bookmark}</span> at
            </>
          ) : release !== null && bookmark === null ? (
            "Fixed at"
          ) : (
            "At change"
          )}{" "}
          <a href={changeHref(wiki.path, commit.commitId)} title={firstLine(commit)} className="font-mono hover:text-foreground hover:underline">
            {shortId(commit.changeId)}
          </a>
        </p>
      )}
    </div>
  );
}

/** The warning of a version that may not have been reviewed, as a release's wiki dialog has it. */
function Unreviewed({ wiki, commit }: { wiki: ShownWiki; commit: CommitSummary }) {
  const compare = compareHref(wiki.path, { from: "trunk()", to: commitRev(commit.commitId), toId: commit.commitId });
  return (
    <Alert tone="warning">
      <AlertTitle>These pages may not have been reviewed</AlertTitle>
      <AlertDescription>
        This version has changes that didn’t come from the wiki’s trunk or a merged proposal. <a href={compare}>Compare it with trunk</a>
      </AlertDescription>
    </Alert>
  );
}

/** Why the version has no pages to show, and what else there is. */
function VersionProblem({ path, view, wiki, page }: { path: string; view: WikiView; wiki: ShownWiki; page: string }) {
  const { version } = wiki;
  const name = <span className="font-mono wrap-anywhere">{version.name}</span>;
  const bookmark = <span className="font-mono wrap-anywhere">{version.bookmark}</span>;
  const trunk = version.kind !== "trunk" && (
    <Button variant="secondary" render={<a href={wikiHref(path, "trunk", page)} />}>
      Read trunk instead
    </Button>
  );
  const release = version.release !== null && (
    <Button variant="secondary" render={<a href={releaseHref(path, version.release.tag)} />}>
      Open the release
    </Button>
  );
  const actions = (
    <div className="flex flex-wrap justify-center gap-2">
      {trunk}
      {release}
    </div>
  );
  switch (version.problem) {
    case "no_version":
      return (
        <EmptyState title={<>{version.name} has no wiki version</>} action={actions}>
          {view.canMaintain
            ? "You can choose the version that its readers see on the page of the release."
            : "This release doesn’t say which pages belong to it."}
        </EmptyState>
      );
    case "conflicted":
      return (
        <EmptyState title="This version is conflicted" action={actions}>
          The bookmark {bookmark} of the wiki points to several changes. Its pages show again once someone has resolved that.
        </EmptyState>
      );
    case "unreadable":
      return (
        <EmptyState title="This version can’t be read" action={actions}>
          {version.bookmark === null ? (
            <>The wiki doesn’t have the change that {name} shows any more.</>
          ) : (
            <>
              {name} shows the bookmark {bookmark}, which the wiki doesn’t have any more.
            </>
          )}
        </EmptyState>
      );
    case "ambiguous":
      return (
        <EmptyState title="More than one change" action={actions}>
          {name} is the start of several IDs, or the ID of a change with several versions. Use more of the change ID, or a commit ID.
        </EmptyState>
      );
    case "no_pages":
      return (
        <EmptyState
          title="Trunk has no pages yet"
          action={
            !view.canMaintain ? undefined : view.webCommits ? (
              <SetUpWiki path={path} label="Add the first page" />
            ) : (
              <FirstPageCommands path={wiki.path} bookmark={wiki.defaultBookmark} />
            )
          }
        >
          The wiki doesn’t have its trunk bookmark {bookmark}.
        </EmptyState>
      );
    default:
      return (
        <EmptyState title={<>No version “{version.requested}”</>} action={actions}>
          It is no published release and no change of the wiki.
        </EmptyState>
      );
  }
}

/** The folders above the page, by name. The home page has none. A `file` that is no page keeps its name. */
function PageBreadcrumb({ path, version, page, file }: { path: string; version: string; page: string; file: boolean }) {
  if (page === "") return null;
  const parts = page.split("/");
  return (
    <Breadcrumb>
      <BreadcrumbList className="text-caption">
        <BreadcrumbItem>
          <BreadcrumbLink href={wikiHref(path, version)}>Home</BreadcrumbLink>
        </BreadcrumbItem>
        {parts.map((part, index) => (
          <Fragment key={index}>
            <BreadcrumbSeparator />
            <BreadcrumbItem className="wrap-anywhere">
              {index === parts.length - 1 ? (
                <BreadcrumbPage>{file ? part : labelOf(part)}</BreadcrumbPage>
              ) : (
                <BreadcrumbLink href={wikiHref(path, version, parts.slice(0, index + 1).join("/"))}>{labelOf(part)}</BreadcrumbLink>
              )}
            </BreadcrumbItem>
          </Fragment>
        ))}
      </BreadcrumbList>
    </Breadcrumb>
  );
}

/** Whether the pages of `version` can be edited: those of a fixed change never change. */
const followsBookmark = (version: ShownVersion) => version.bookmark !== null;

/** What a reader can do with the page: edit it, or add another one beside it. */
function PageActions({ path, version, page }: { path: string; version: ShownVersion; page: WikiPage }) {
  if (!followsBookmark(version)) return null;
  const { content } = page;
  const editable = page.state === "page" && content?.kind === "file" && !content.binary && !content.truncated;
  const folder = page.file === null ? (page.state === "folder" ? page.path : "") : page.file.split("/").slice(0, -1).join("/");
  return (
    <div className="ms-auto flex shrink-0 items-center gap-2">
      <AddPage path={path} version={version.requested} folder={folder} />
      {editable && (
        <Button variant="secondary" size="sm" render={<a href={wikiEditHref(path, version.requested, page.path)} />}>
          <HugeiconsIcon icon={PencilEdit02Icon} strokeWidth={2} aria-hidden />
          Edit page
        </Button>
      )}
    </div>
  );
}

type PageProps = { path: string; wiki: ShownWiki; page: WikiPage; commit: CommitSummary };
/** `editable`: a user can add the page where it is missing. */
type Editable = { editable: boolean };

function Page({ path, wiki, page, commit, editable }: PageProps & Editable) {
  if (page.state === "folder") return <Folder path={path} wiki={wiki} page={page} editable={editable} />;
  if (page.state === "file") {
    return (
      <EmptyState
        title="This file is no page"
        action={
          <Button variant="secondary" render={<a href={codeHref(wiki.path, commitRev(commit.commitId), page.path)} />}>
            Open the file
          </Button>
        }
      >
        <span className="font-mono wrap-anywhere">{page.path}</span> is in the wiki’s repository, but pages are Markdown files.
      </EmptyState>
    );
  }
  if (page.state === "missing" || page.file === null || page.content === null) return <MissingPage path={path} wiki={wiki} page={page} editable={editable} />;
  const { file } = page;
  return (
    <>
      <PageContent path={path} wiki={wiki} page={page} commit={commit} file={file} content={page.content} />
      <footer className="mt-2 flex min-w-0 flex-wrap items-baseline gap-x-1 border-t pt-3 text-caption text-muted-foreground">
        <a href={codeHref(wiki.path, commitRev(commit.commitId), file)} className="font-mono wrap-anywhere hover:text-foreground hover:underline">
          {file}
        </a>
        {page.lastChange && (
          <>
            <span aria-hidden>·</span>
            <span>last changed in</span>
            <a
              href={changeHref(wiki.path, page.lastChange.commitId)}
              title={firstLine(page.lastChange)}
              className="font-mono hover:text-foreground hover:underline"
            >
              {shortId(page.lastChange.changeId)}
            </a>
            <span>by {commitAuthor(page.lastChange)},</span>
            <Time value={page.lastChange.author.timestamp} />
          </>
        )}
      </footer>
    </>
  );
}

/** The document of a page, or why it can't be shown as one. */
async function PageContent({ path, wiki, page, commit, file, content }: PageProps & { file: string; content: FileView }) {
  const raw = rawHref(wiki.path, commit.commitId, file);
  const download = (
    <Button variant="secondary" render={<a href={raw} />}>
      Open the raw file
    </Button>
  );
  if (content.kind === "conflict") return <ConflictedPage wiki={wiki} commit={commit} file={file} content={content} />;
  if (content.text === null && content.size > 0) {
    return (
      <EmptyState title="This page isn’t text" action={download}>
        The file <span className="font-mono wrap-anywhere">{file}</span> isn’t readable as UTF-8 text.
      </EmptyState>
    );
  }
  if (content.truncated) {
    return (
      <EmptyState title="This page is too large to show" action={download}>
        The file <span className="font-mono wrap-anywhere">{file}</span> has {formatSize(content.size)}.
      </EmptyState>
    );
  }
  const document = readMarkdown(content.text ?? "");
  const targets = linkTargets(document);
  const links = targets.length === 0 ? [] : await settle(wikiLinks(path, commit.commitId, file, targets));
  return (
    <>
      {"failed" in links && <Problem message={`The links of this page can’t be shown: ${links.failed}`} />}
      <WikiDocument
        path={path}
        wikiPath={wiki.path}
        version={wiki.version.requested}
        commitId={commit.commitId}
        page={page.path}
        document={document}
        links={new Map("failed" in links ? [] : targets.map((target, index) => [target, links[index]]))}
      />
    </>
  );
}

/** A page with a jj conflict: its sides, as the Code page shows them. */
async function ConflictedPage({
  wiki,
  commit,
  file,
  content,
}: {
  wiki: ShownWiki;
  commit: CommitSummary;
  file: string;
  content: FileView;
}) {
  const lines = !content.tooLarge && !content.kindConflict;
  const detail = lines ? await settle(conflictFile(wiki.path, commitRev(commit.commitId), file)) : null;
  const shown =
    detail !== null && !("failed" in detail) && !detail.file.truncated && ["content", "add-add"].includes(detail.file.kind)
      ? toConflictFile(detail.file)
      : null;
  return (
    <>
      <Alert tone="warning">
        <AlertTitle>This page has a conflict</AlertTitle>
        <AlertDescription>
          Several edits of <span className="font-mono wrap-anywhere">{file}</span> don’t fit together in this version. It shows as a page again once someone has resolved them.
          {shown === null && (
            <>
              {" "}
              <a href={codeHref(wiki.path, commitRev(commit.commitId), file)}>Open the file</a>
            </>
          )}
        </AlertDescription>
      </Alert>
      {shown !== null && <ConflictView file={shown} changeId={commit.changeId} />}
    </>
  );
}

/** A folder without a `README.md`: the pages in it. */
function Folder({ path, wiki, page, editable }: { path: string; wiki: ShownWiki; page: WikiPage } & Editable) {
  const nodes = page.path.split("/").filter(Boolean).reduce<TreeNode[]>(
    (level, name) => level.find((node) => node.children !== null && node.key.split("/").at(-1) === name)?.children ?? [],
    treeOf(wiki.pages),
  );
  return (
    <>
      <TypographyH1 className="wrap-anywhere">{pageTitle(page.path)}</TypographyH1>
      {editable && (
        <WithAccount>
          <p className="text-label text-muted-foreground">
            This folder has no page of its own.{" "}
            <TypographyLink href={wikiEditHref(path, wiki.version.requested, page.path)}>Write one</TypographyLink>
          </p>
        </WithAccount>
      )}
      {nodes.length === 0 ? (
        <p className="text-label text-muted-foreground">This folder has no pages.</p>
      ) : (
        <ul className="flex flex-col gap-2 text-body">
          {nodes.map((node) => (
            <li key={node.key} className="wrap-anywhere">
              <TypographyLink href={wikiHref(path, wiki.version.requested, node.page ?? node.key)}>{node.label}</TypographyLink>
            </li>
          ))}
        </ul>
      )}
    </>
  );
}

function MissingPage({ path, wiki, page, editable }: { path: string; wiki: ShownWiki; page: WikiPage } & Editable) {
  const { version } = wiki;
  const name = page.path.toLowerCase();
  const similar = wiki.pages.find((other) => other.path.toLowerCase() === name);
  const elsewhere = [
    ...(page.elsewhere.trunk ? [{ version: "trunk", label: "trunk" }] : []),
    ...page.elsewhere.releases.map((tag) => ({ version: releaseWikiVersion(tag), label: tag })),
  ];
  return (
    <EmptyState
      title="This version has no such page"
      action={
        <div className="flex flex-wrap justify-center gap-2">
          {editable && (
            <WithAccount>
              <Button render={<a href={wikiEditHref(path, version.requested, page.path)} />}>Create this page</Button>
            </WithAccount>
          )}
          <Button variant="secondary" render={<a href={wikiHref(path, version.requested)} />}>
            Go to the home page
          </Button>
        </div>
      }
    >
      {versionLabel(version)} has no page <span className="font-mono wrap-anywhere">{page.path}</span>.
      {similar && (
        <>
          {" "}
          Did you mean{" "}
          <a href={wikiHref(path, version.requested, similar.path)} className="text-accent hover:underline">{similar.path}</a>?
        </>
      )}
      {elsewhere.length > 0 && (
        <>
          {" "}
          It is in{" "}
          {elsewhere.map((other, index) => (
            <span key={other.version}>
              {index > 0 && ", "}
              <a href={wikiHref(path, other.version, page.path)} className="text-accent hover:underline">{other.label}</a>
            </span>
          ))}
          .
        </>
      )}
    </EmptyState>
  );
}

const byLabel = new Intl.Collator("en", { numeric: true });

/** The pages as a tree by the folders of their files: the home page, then folders, then pages. */
function treeOf(pages: readonly WikiPageEntry[]): TreeNode[] {
  const root: TreeNode = { key: "", label: "Home", page: null, conflicted: false, children: [] };
  const folders = new Map([["", root]]);
  const folderOf = (key: string): TreeNode => {
    const known = folders.get(key);
    if (known !== undefined) return known;
    const slash = key.lastIndexOf("/");
    const folder: TreeNode = { key, label: labelOf(key.slice(slash + 1)), page: null, conflicted: false, children: [] };
    folders.set(key, folder);
    folderOf(key.slice(0, Math.max(0, slash))).children?.push(folder);
    return folder;
  };
  for (const { path, file, index, conflicted } of pages) {
    const slash = file.lastIndexOf("/");
    const folder = folderOf(file.slice(0, Math.max(0, slash)));
    if (index) {
      folder.page = path;
      folder.conflicted = conflicted;
    } else {
      folder.children?.push({ key: file, label: labelOf(file.slice(slash + 1).replace(/\.md$/, "")), page: path, conflicted, children: null });
    }
  }
  for (const folder of folders.values()) {
    folder.children?.sort(
      (a, b) => Number(a.children === null) - Number(b.children === null) || byLabel.compare(a.label, b.label),
    );
  }
  const nodes = root.children ?? [];
  return root.page === null ? nodes : [{ ...root, children: null }, ...nodes];
}
