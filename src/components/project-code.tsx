import { Fragment, type ReactNode } from "react";
import { visitorUser } from "$/auth";
import { type CommitEffects, commitEffects } from "$/ci_effects";
import {
  browseFiles,
  type CommitSummary,
  conflictFile,
  fileLog,
  type FileSymbols,
  fileSymbols,
  type LogPage,
  type NoOutline,
  type PathView,
  projectLog,
  projectRefs,
  resolveRevision,
  type SymbolKind,
} from "$/reads";
import { type Failed, Problem, callFailure, settle } from "@/components/problem";
import { CodeFileTree, type TreeDir } from "@/components/code-file-tree";
import { FileIcon, treeItem } from "@/components/file-icon";
import type { FileIconName } from "@/components/file-icons.generated";
import { FileName } from "@/components/file-name";
import { EffectBadge, type EffectsByCommit, effectsByCommit } from "@/components/ci/effect-badge";
import { CommitLine } from "@/components/commit-line";
import { Entries, FileContent } from "@/components/project-files";
import { Time } from "@/components/time";
import { RevsetField } from "@/components/revset-field";
import { Badge } from "@/components/ui/badge";
import {
  Breadcrumb,
  BreadcrumbItem,
  BreadcrumbLink,
  BreadcrumbList,
  BreadcrumbPage,
  BreadcrumbSeparator,
} from "@/components/ui/breadcrumb";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { ChangeId } from "@/components/ui/change-id";
import { type ConflictFile, ConflictView } from "@/components/ui/conflict-view";
import { ScrollArea } from "@/components/ui/scroll-area";
import { Tabs, TabsContent, TabsCount, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { toConflictFile } from "@/lib/conflicts";
import {
  changeHref,
  codeHref,
  commitRev,
  compareHref,
  pageOffset,
  parentDirs,
  projectHref,
  withSearch,
  type SearchParams,
} from "@/lib/project-route";
import { commitAuthor, firstLine } from "@/lib/format";
import { rangeSides, revsetRefs, type RevsetRefs } from "@/lib/revset";
import { cn } from "@/lib/utils";
import { OutlineBar } from "@/components/shell/outline";

/** Changes of a page of the rail and of the History tab. */
const RAIL_ROWS = 20;

/** The revision of `/code`, which names none, as `browseFiles` reads it. */
const DEFAULT_REV = "trunk()";

/** The line the rail lists when the URL names none: trunk and its ancestors, newest first. */
const DEFAULT_LINE = "::trunk()";

type Tab = "symbols" | "history";

/**
 * The state of the Changes rail in the URL: the revset of the line it lists (`?revset=`;
 * `::trunk()` by default, kept out of the URL), the changes of it skipped before its page
 * (`?offset=`), and the open tab of a file's sidebar (`?tab=history`; Symbols by default).
 */
type RailState = { revset: string; offset: number; tab: Tab };

function railState(searchParams: SearchParams): RailState {
  const revset = searchParams.get("revset")?.trim() ?? "";
  return {
    revset: revset === DEFAULT_LINE ? "" : revset,
    offset: pageOffset(searchParams),
    tab: searchParams.get("tab") === "history" ? "history" : "symbols",
  };
}

function lineOf(state: RailState): string {
  return state.revset || DEFAULT_LINE;
}

function railSearch(state: RailState): URLSearchParams {
  const search = new URLSearchParams();
  if (state.revset) search.set("revset", state.revset);
  if (state.offset > 0) search.set("offset", String(state.offset));
  if (state.tab === "history") search.set("tab", "history");
  return search;
}

/** What the rail or the History tab shows besides the selected change. */
type Rail = {
  /** A page of the line: all of it beside a directory, the changes that touch the file in History. */
  log: LogPage | Failed;
  /** The bookmarks and tags the revset field suggests; `null` when they could not be read. */
  refs: RevsetRefs | null;
  /** The selected change is not on the line, so no row of it is tinted. */
  offLine: boolean;
  /** How the effects of the changes and of the selected one went. */
  effects: EffectsByCommit;
};

/**
 * Reads what the rail shows: a page of the line (narrowed to `file` in History), the refs, and
 * whether `selected` is on the line. A failed read of the refs leaves out the suggestions, and a
 * failed check counts the change as on the line, so neither keeps the page from rendering.
 */
async function loadRail(
  path: string,
  state: RailState,
  file: string | null,
  selected: CommitSummary | null,
): Promise<Rail> {
  const line = lineOf(state);
  const [log, refs, offLine] = await Promise.all([
    settle(
      file === null
        ? projectLog(path, line, state.offset, RAIL_ROWS)
        : fileLog(path, line, file, state.offset, RAIL_ROWS),
    ),
    projectRefs(path).then(revsetRefs, () => null),
    selected
      ? projectLog(path, `${commitRev(selected.commitId)} & (${line})`, 0, 1).then(
          (page) => page.commits.length === 0,
          () => false,
        )
      : Promise.resolve(false),
  ]);
  const commits = new Set("failed" in log ? [] : log.commits.map((commit) => commit.commitId));
  if (selected) commits.add(selected.commitId);
  return { log, refs, offLine, effects: effectsByCommit(await commitEffects(path, [...commits])) };
}

/**
 * The Code section: `/{owner}/{project}/code` and `/{owner}/{project}/code/{rev}/{file…}`. The
 * main column has the change the page reads (`rev`, the default bookmark when `null`) with a
 * link to its diff, then the entries of a directory or the content of a file. Beside a directory
 * is the Changes rail, the history of one line (trunk's by default) whose rows select the
 * revision and keep the path; beside a file is its sidebar, with the file's Symbols (first, the
 * default) and its History on the same line.
 */
export async function ProjectCode({
  path,
  rev,
  file,
  searchParams,
}: {
  path: string;
  rev: string | null;
  file: string;
  searchParams: SearchParams;
}) {
  if ((await visitorUser()) === null) return <VisitorCode path={path} rev={rev} file={file} />;
  const state = railState(searchParams);
  // The page itself, without the rail's page; `offset` and `tab` belong to the rail.
  const here = rev === null ? projectHref(path, "/code") : codeHref(path, rev, file);
  // Links into other paths keep the rail's line and page, and open a file on its Symbols.
  const pathSearch = railSearch({ ...state, tab: "symbols" });
  let read: { view: PathView; conflict: ConflictFile | null };
  try {
    read = await readPath(path, rev, file);
  } catch (error) {
    const failed = callFailure(error);
    // The revision may hold no such path; it still has a change, which the rail shows.
    const revision = await settle(resolveRevision(path, rev ?? DEFAULT_REV));
    const selected = "failed" in revision ? null : revision.commit;
    const rail = await loadRail(path, state, null, selected);
    return (
      <CodeLayout
        breadcrumb={<CodeBreadcrumb path={path} rev={rev ?? DEFAULT_REV} file={file} search={pathSearch} />}
        aside={<ChangesRail path={path} here={here} file={file} state={state} rail={rail} selected={selected} />}
      >
        <Problem message={failed} />
      </CodeLayout>
    );
  }

  const { view } = read;
  const top = (rail: Rail) => (
    <CommitLine
      commit={view.commit}
      href={changeHref(path, view.commit.commitId)}
      effects={rail.effects.get(view.commit.commitId)}
    />
  );
  const breadcrumb = <CodeBreadcrumb path={path} rev={view.rev} file={view.path} search={pathSearch} />;

  if (view.entries) {
    const rail = await loadRail(path, state, null, view.commit);
    return (
      <CodeLayout
        breadcrumb={breadcrumb}
        aside={<ChangesRail path={path} here={here} file={view.path} state={state} rail={rail} selected={view.commit} />}
      >
        {top(rail)}
        <Entries path={path} view={view} search={pathSearch} />
      </CodeLayout>
    );
  }

  const [symbols, history, tree] = await Promise.all([
    settle(fileSymbols(path, commitRev(view.commit.commitId), view.path)),
    loadRail(path, state, view.path, view.commit),
    loadTree(path, view),
  ]);
  return (
    <CodeLayout
      breadcrumb={breadcrumb}
      tree={<FileTree key={view.commit.commitId} path={path} view={view} tree={tree} search={pathSearch} />}
      aside={<FileSidebar path={path} here={here} view={view} state={state} symbols={symbols} history={history} />}
    >
      {top(history)}
      <FileOrConflict path={path} read={read} search={pathSearch} />
    </CodeLayout>
  );
}

/**
 * The Code page of a visitor without an account: the entries or the file alone. A crawler would
 * otherwise follow every row of the rail for every file, and each of those pages reads a log.
 *
 * It is also what a user sees first. So it has the elements of their own page at the same places,
 * which then keeps the code as it is, and outlines where that has the rail and the file tree.
 */
async function VisitorCode({ path, rev, file }: { path: string; rev: string | null; file: string }) {
  const read = await settle(readPath(path, rev, file));
  const failed = "failed" in read;
  const search = new URLSearchParams();
  const isFile = !failed && read.view.file !== null;
  return (
    <CodeLayout
      waiting
      breadcrumb={<CodeBreadcrumb path={path} rev={failed ? (rev ?? DEFAULT_REV) : read.view.rev} file={failed ? file : read.view.path} search={search} />}
      tree={isFile && <SideOutline title="Files" />}
      aside={<SideOutline title={isFile ? null : "Changes"} />}
    >
      {failed ? <Problem message={read.failed} /> : <CommitLine commit={read.view.commit} href={changeHref(path, read.view.commit.commitId)} />}
      {!failed && (read.view.entries ? <Entries path={path} view={read.view} search={search} /> : <FileOrConflict path={path} read={read} search={search} />)}
      <p className="text-caption text-muted-foreground account:hidden">Sign in to see the history of this path and browse other changes.</p>
    </CodeLayout>
  );
}

/** The file that the page shows, or the sides of its conflict. */
function FileOrConflict({ path, read: { view, conflict }, search }: { path: string; read: { view: PathView; conflict: ConflictFile | null }; search: URLSearchParams }) {
  if (!view.file) return null;
  return conflict ? <ConflictView file={conflict} changeId={view.commit.changeId} /> : <FileContent path={path} view={view} file={view.file} search={search} />;
}

/** The outline of the rail or of the file tree, until the own page of a user has them. */
function SideOutline({ title }: { title: string | null }) {
  return (
    <Card size="sm" aria-hidden className="min-h-0 flex-1 gap-0 p-0">
      {title === null ? (
        <div className="p-3">
          <OutlineBar className="h-9 w-full rounded-md" />
        </div>
      ) : (
        <h2 className="px-3 pt-3 pb-2 text-label font-bold text-foreground">{title}</h2>
      )}
      <div className="flex flex-col gap-3 px-3 pt-1 pb-4">
        {["w-3/5", "w-4/5", "w-1/2", "w-2/3", "w-3/4", "w-2/5", "w-3/5", "w-1/2"].map((width, index) => (
          <OutlineBar key={index} className={cn("h-3.5 rounded-sm", width)} />
        ))}
      </div>
    </Card>
  );
}

/**
 * The path `file` of `rev`, and its conflict as regions when it is a conflict of lines
 * (`content`, `add-add`) whose regions are complete; other conflicts keep the materialized text.
 */
async function readPath(
  path: string,
  rev: string | null,
  file: string,
): Promise<{ view: PathView; conflict: ConflictFile | null }> {
  const view = await browseFiles(path, rev, file);
  if (view.file?.kind !== "conflict" || view.file.tooLarge || view.file.kindConflict) {
    return { view, conflict: null };
  }
  const detail = await conflictFile(path, commitRev(view.commit.commitId), view.path);
  const lines = detail.file.kind === "content" || detail.file.kind === "add-add";
  return { view, conflict: lines && !detail.file.truncated ? toConflictFile(detail.file) : null };
}

/**
 * The breadcrumb over a row of the file tree (from `xl`), the main column, and `aside` (from
 * `lg`; stacked below it). Both sidebars stick 12px below the window's top (the gap the file
 * header's cover fills), as the file's header does, and scroll on their own. Each is shorter than
 * the window by that 12px and the shell's bottom padding (32px, 40px from `xl`): taller, the end
 * of the page would push it up.
 */
function CodeLayout({
  breadcrumb,
  tree,
  aside,
  waiting = false,
  children,
}: {
  breadcrumb: ReactNode;
  tree?: ReactNode;
  aside?: ReactNode;
  /** The sidebars are outlines, for a browser that is signed in. */
  waiting?: boolean;
  children: ReactNode;
}) {
  return (
    <div className="flex min-w-0 flex-col gap-3">
      {breadcrumb}
      <div className="flex min-w-0 flex-col items-stretch gap-4 lg:flex-row lg:items-start">
        {tree && (
          <nav
            aria-label="Files"
            className={cn("hidden w-[260px] shrink-0 xl:sticky xl:top-3 xl:h-[calc(100dvh-3.25rem)] xl:flex-col", waiting ? "xl:account:flex" : "xl:flex")}
          >
            {tree}
          </nav>
        )}
        <div data-slot="code-main" className="flex min-w-0 flex-1 flex-col gap-3">
          {children}
        </div>
        {aside && (
          <aside className={cn("w-full shrink-0 lg:sticky lg:top-3 lg:max-h-[calc(100dvh-2.75rem)] lg:w-[300px] lg:flex-col xl:max-h-[calc(100dvh-3.25rem)]", waiting ? "hidden account:block lg:account:flex" : "lg:flex")}>
            {aside}
          </aside>
        )}
      </div>
    </div>
  );
}

/** The directories the file tree starts with, and the icons of their entries by name. */
type InitialTree = { dirs: Record<string, TreeDir>; icons: Partial<Record<FileIconName, ReactNode>> };

/**
 * Reads the directories above the file `view` at the page's commit: the ones the file tree starts
 * with open. The tree gets each entry's icon names, and the server renders those icons once, so
 * the icon table stays on the server unless the reader opens another directory.
 */
async function loadTree(path: string, view: PathView): Promise<InitialTree> {
  const dirs = parentDirs(view.path);
  const rev = commitRev(view.commit.commitId);
  const reads = await Promise.all(dirs.map((dir) => settle(browseFiles(path, rev, dir))));
  const names = new Set<FileIconName>();
  const tree: Record<string, TreeDir> = {};
  dirs.forEach((dir, index) => {
    const read = reads[index];
    if ("failed" in read) {
      tree[dir] = read;
      return;
    }
    const items = (read.entries ?? []).map(treeItem);
    for (const item of items) {
      if (item.icon) names.add(item.icon);
      if (item.open) names.add(item.open);
    }
    tree[dir] = { items, truncated: read.entriesTruncated };
  });
  return { dirs: tree, icons: Object.fromEntries([...names].map((name) => [name, <FileIcon key={name} icon={name} />])) };
}

/**
 * The file tree beside a file (`CodeFileTree`), in a card that fills its column, as tall as the
 * window allows, and scrolls under `ScrollArea`'s overlay bar. It is keyed by the commit, so a
 * file of another revision starts a fresh tree.
 */
function FileTree({
  path,
  view,
  tree,
  search,
}: {
  path: string;
  view: PathView;
  tree: InitialTree;
  search: URLSearchParams;
}) {
  return (
    <Card size="sm" className="min-h-0 flex-1 gap-0 p-0">
      <h2 className="px-3 pt-3 pb-2 text-label font-bold text-foreground">Files</h2>
      <ScrollArea className="flex-1" viewportClassName="pb-2">
        <CodeFileTree
          path={path}
          rev={view.rev}
          read={commitRev(view.commit.commitId)}
          current={view.path}
          search={search.toString()}
          dirs={tree.dirs}
          icons={tree.icons}
        />
      </ScrollArea>
    </Card>
  );
}

/** The path of the page from the project's root; the rail, not this, picks the revision. */
function CodeBreadcrumb({
  path,
  rev,
  file,
  search,
}: {
  path: string;
  rev: string;
  file: string;
  search: URLSearchParams;
}) {
  const parts = file.split("/").filter(Boolean);
  const name = path.split("/").at(-1) ?? path;
  return (
    <Breadcrumb>
      <BreadcrumbList>
        <BreadcrumbItem>
          {parts.length === 0 ? (
            <BreadcrumbPage className="font-mono">{name}</BreadcrumbPage>
          ) : (
            <BreadcrumbLink href={codeHref(path, rev, "", search)} className="font-mono">
              {name}
            </BreadcrumbLink>
          )}
        </BreadcrumbItem>
        {parts.map((part, index) => (
          <Fragment key={index}>
            <BreadcrumbSeparator />
            {/* A crumb leaves room for its separator, so both stay on one line of a phone. */}
            <BreadcrumbItem className="max-w-[min(100%-1.25rem,28rem)]">
              {index === parts.length - 1 ? (
                <BreadcrumbPage className="min-w-0 font-mono">
                  <FileName>{part}</FileName>
                </BreadcrumbPage>
              ) : (
                <BreadcrumbLink
                  href={codeHref(path, rev, parts.slice(0, index + 1).join("/"), search)}
                  className="min-w-0 font-mono"
                >
                  <FileName data-slot="link-underline-text" className="-mb-px">{part}</FileName>
                </BreadcrumbLink>
              )}
            </BreadcrumbItem>
          </Fragment>
        ))}
      </BreadcrumbList>
    </Breadcrumb>
  );
}

function ChangesRail({
  path,
  here,
  file,
  state,
  rail,
  selected,
}: {
  path: string;
  here: string;
  file: string;
  state: RailState;
  rail: Rail;
  selected: CommitSummary | null;
}) {
  const count = "failed" in rail.log ? null : rail.log.count;
  return (
    <Card size="sm" className="gap-0 p-0 lg:min-h-0">
      <header className="flex items-baseline justify-between gap-2 px-3 pt-3 pb-2">
        <h2 className="text-label font-bold text-foreground">Changes</h2>
        {count !== null && (
          <span className="text-caption text-muted-foreground tabular-nums">{count.toLocaleString("en")}</span>
        )}
      </header>
      <div className="lg:min-h-0 lg:overflow-y-auto">
        <LogPanel
          path={path}
          here={here}
          file={file}
          state={{ ...state, tab: "symbols" }}
          rail={rail}
          selected={selected}
        />
      </div>
      {selected && <BrowseAt path={path} commit={selected} state={state} />}
    </Card>
  );
}

/** A file's sidebar: its Symbols (first, the default) and its History, in one card. */
function FileSidebar({
  path,
  here,
  view,
  state,
  symbols,
  history,
}: {
  path: string;
  here: string;
  view: PathView;
  state: RailState;
  symbols: FileSymbols | Failed;
  history: Rail;
}) {
  const symbolCount = "failed" in symbols ? null : symbols.symbols.length;
  const historyCount = "failed" in history.log ? null : history.log.count;
  return (
    <Card size="sm" className="gap-0 p-0 lg:min-h-0">
      {/* A new file opens on the tab its URL names, not the one the last file had open. */}
      <Tabs key={view.path} defaultValue={state.tab} className="gap-0 lg:min-h-0 lg:flex-1">
        <div className="p-3">
          <TabsList variant="segmented" size="lg" className="w-full">
            <TabsTrigger value="symbols" className="flex-1">
              Symbols
              {symbolCount !== null && symbolCount > 0 && <TabsCount value={symbolCount} />}
            </TabsTrigger>
            <TabsTrigger value="history" className="flex-1">
              History
              {historyCount !== null && <TabsCount value={historyCount} />}
            </TabsTrigger>
          </TabsList>
        </div>
        <TabsContent value="symbols" className="pb-3 lg:min-h-0 lg:overflow-y-auto">
          <SymbolList outline={symbols} />
        </TabsContent>
        <TabsContent value="history" className="lg:min-h-0 lg:overflow-y-auto">
          <LogPanel
            path={path}
            here={here}
            file={view.path}
            narrowed
            state={{ ...state, tab: "history" }}
            rail={history}
            selected={view.commit}
          />
        </TabsContent>
      </Tabs>
      <BrowseAt path={path} commit={view.commit} state={state} />
    </Card>
  );
}

/** The one action of the rail and the sidebar: the root directory at the selected change. */
function BrowseAt({ path, commit, state }: { path: string; commit: CommitSummary; state: RailState }) {
  const search = railSearch({ revset: state.revset, offset: state.offset, tab: "symbols" });
  return (
    <div className="border-t p-3">
      <Button
        variant="secondary"
        size="sm"
        className="w-full"
        render={<a href={codeHref(path, commitRev(commit.commitId), "", search)} />}
      >
        Browse files at <span className="font-mono">{shortRev(commit)}</span>
      </Button>
    </div>
  );
}

/**
 * A short revision that names `commit`: its change ID as jj shows it, or its commit ID when the
 * change is divergent and the change ID names more than one commit.
 */
function shortRev(commit: CommitSummary): string {
  return commit.divergent
    ? commit.commitId.slice(0, Math.max(8, commit.commitPrefixLen))
    : commit.changeId.slice(0, Math.max(8, commit.changePrefixLen));
}

/**
 * The line's field, the selected change when it is off the line, a page of the line, and its
 * pager. Each row selects its revision for `file`. `narrowed`: the page has only the changes
 * that touch `file` (the History tab).
 */
function LogPanel({
  path,
  here,
  file,
  narrowed = false,
  state,
  rail,
  selected,
}: {
  path: string;
  here: string;
  file: string;
  narrowed?: boolean;
  state: RailState;
  rail: Rail;
  selected: CommitSummary | null;
}) {
  const { log } = rail;
  const pageHref = (offset: number) => withSearch(here, railSearch({ ...state, offset }));
  const line = lineOf(state);
  return (
    <div className="flex flex-col">
      <LineField path={path} here={here} line={line} refs={rail.refs} tab={state.tab} />
      {selected && rail.offLine && (
        <ul className="border-t">
          <ChangeRow
            path={path}
            commit={selected}
            href={codeHref(path, commitRev(selected.commitId), file, railSearch(state))}
            effects={rail.effects.get(selected.commitId)}
            current
            note={
              <>
                Not on <span className="font-mono">{state.revset || "trunk"}</span> ·{" "}
                <a
                  href={withSearch(here, railSearch({ ...state, revset: `::${shortRev(selected)}`, offset: 0 }))}
                  className="relative z-10 text-accent hover:text-accent-hover"
                >
                  Show its history
                </a>
              </>
            }
          />
        </ul>
      )}
      {"failed" in log ? (
        <div className="px-3 pb-3">
          <Problem message={log.failed} />
        </div>
      ) : log.commits.length === 0 ? (
        <p className="px-3 pb-3 text-caption wrap-anywhere text-muted-foreground">
          {narrowed ? (
            <>
              No change of <span className="font-mono">{line}</span> touches <span className="font-mono">{file}</span>.
            </>
          ) : (
            <>
              The revset <span className="font-mono">{line}</span> has no changes
              {state.offset > 0 && " after this page"}.
            </>
          )}
        </p>
      ) : (
        <ul className="divide-y divide-border border-y">
          {log.commits.map((commit) => (
            <ChangeRow
              key={commit.commitId}
              path={path}
              commit={commit}
              href={codeHref(path, commitRev(commit.commitId), file, railSearch(state))}
              effects={rail.effects.get(commit.commitId)}
              current={commit.commitId === selected?.commitId}
            />
          ))}
        </ul>
      )}
      {(state.offset > 0 || (!("failed" in log) && log.more)) && (
        <div className="flex items-center gap-3 px-3 py-2 text-caption">
          {state.offset > 0 && (
            <a href={pageHref(Math.max(0, state.offset - RAIL_ROWS))} className="text-accent hover:text-accent-hover">
              ← Newer
            </a>
          )}
          {!("failed" in log) && log.more && (
            <a href={pageHref(state.offset + log.commits.length)} className="text-accent hover:text-accent-hover">
              Older →
            </a>
          )}
        </div>
      )}
    </div>
  );
}

/**
 * The line of the rail as a combobox that suggests bookmarks and tags (picking one lists its
 * history) and takes any revset. A range also offers to compare its sides.
 */
function LineField({
  path,
  here,
  line,
  refs,
  tab,
}: {
  path: string;
  here: string;
  line: string;
  refs: RevsetRefs | null;
  tab: Tab;
}) {
  const range = rangeSides(line);
  return (
    <form method="get" action={here} className="flex flex-col gap-1.5 px-3 pb-3">
      {tab === "history" && <input type="hidden" name="tab" value="history" />}
      <RevsetField
        key={line}
        name="revset"
        label="Line of changes"
        defaultValue={line}
        placeholder={DEFAULT_LINE}
        refs={refs}
        line
        submitOnPick
      />
      {range && (
        <a href={compareHref(path, range)} className="text-caption text-accent hover:text-accent-hover">
          Compare {range.from} → {range.to}
        </a>
      )}
    </form>
  );
}

/**
 * A change of the rail: its change ID, author and age, and its description, which selects it.
 * The selected change is tinted; `note` says more about it.
 */
function ChangeRow({
  path,
  commit,
  href,
  effects,
  current,
  note,
}: {
  path: string;
  commit: CommitSummary;
  href: string;
  effects: CommitEffects | undefined;
  current: boolean;
  note?: ReactNode;
}) {
  const title = firstLine(commit);
  const author = commitAuthor(commit);
  return (
    <li className={cn("group relative px-3 py-2", current ? "bg-accent-subtle" : "hover:bg-secondary/50")}>
      <div className="flex min-w-0 items-center gap-2 text-caption">
        <ChangeId
          id={commit.changeId}
          prefixLength={commit.changePrefixLen}
          className={cn("relative z-10 shrink-0", current && "[&_span]:text-accent")}
        />
        {commit.conflicted && (
          <Badge tone="warning" size="sm">
            Conflict
          </Badge>
        )}
        {commit.divergent && (
          <Badge tone="danger" size="sm">
            Divergent
          </Badge>
        )}
        <EffectBadge effects={effects} />
        <span className="ms-auto min-w-0 truncate text-muted-foreground">
          {author && `${author} · `}
          <Time value={commit.author.timestamp} format="narrow" />
        </span>
      </div>
      <div className="flex min-w-0 items-baseline gap-2">
        <a
          href={href}
          aria-current={current ? "page" : undefined}
          title={commit.description}
          className="min-w-0 flex-1 truncate text-label text-foreground after:absolute after:inset-0"
        >
          {title}
        </a>
        <a
          href={changeHref(path, commit.commitId)}
          className={cn(
            "relative z-10 shrink-0 text-caption text-accent hover:text-accent-hover",
            !current && "opacity-0 group-hover:opacity-100 focus-visible:opacity-100 [@media(hover:none)]:opacity-100",
          )}
        >
          View change →
        </a>
      </div>
      {note && <p className="text-caption text-muted-foreground">{note}</p>}
    </li>
  );
}

/** Symbols grouped by what they declare, in this order; each group in file order. */
const SYMBOL_GROUPS: { label: string; kinds: SymbolKind[] }[] = [
  { label: "Modules", kinds: ["module"] },
  { label: "Types", kinds: ["struct", "class", "enum", "trait", "interface", "type"] },
  { label: "Implementations", kinds: ["impl"] },
  { label: "Functions", kinds: ["fn"] },
  { label: "Constants", kinds: ["const"] },
];

const NO_OUTLINE: Record<NoOutline, string> = {
  language:
    "Symbols are listed for Rust, TypeScript, JavaScript, Python, Go, Nix, C/C++, Zig, Shell, Java, C#, Ruby, Lua, Elixir, TOML, and Markdown files.",
  binary: "This file is binary, so it has no symbols.",
  too_large: "This file is too large to list its symbols.",
  conflict: "This file is conflicted at this revision, so its symbols are not listed.",
  not_file: "Symbolic links and submodules have no symbols.",
  unparsable: "This file is too much for the parser, so its symbols are not listed.",
};

function SymbolList({ outline }: { outline: FileSymbols | Failed }) {
  const note = (text: string) => <p className="px-3 text-caption text-muted-foreground">{text}</p>;
  if ("failed" in outline) return note(`Symbols are unavailable: ${outline.failed}`);
  if (outline.unavailable) return note(NO_OUTLINE[outline.unavailable]);
  if (outline.symbols.length === 0) return note("No declarations found in this file.");
  return (
    <div className="flex flex-col gap-3">
      {SYMBOL_GROUPS.map(({ label, kinds }) => {
        const symbols = outline.symbols.filter((symbol) => kinds.includes(symbol.kind));
        if (symbols.length === 0) return null;
        return (
          <section key={label} aria-label={label} className="flex flex-col">
            <h3 className="px-3 pb-1 text-caption text-muted-foreground">{label}</h3>
            <ul>
              {symbols.map((symbol) => (
                <li key={`${symbol.line}:${symbol.name}`}>
                  <a
                    href={`#L${symbol.line}`}
                    className="flex min-w-0 items-baseline gap-2 px-3 py-0.5 font-mono text-caption text-foreground hover:bg-secondary/50"
                  >
                    <span className="shrink-0 text-muted-foreground">{symbol.kind === "module" ? "mod" : symbol.kind}</span>
                    <span className="min-w-0 flex-1 truncate">{symbol.name}</span>
                    <span className="shrink-0 text-muted-foreground tabular-nums">{symbol.line}</span>
                  </a>
                </li>
              ))}
            </ul>
          </section>
        );
      })}
      {outline.truncated && note(`Showing the first ${outline.symbols.length} symbols of this file.`)}
    </div>
  );
}
