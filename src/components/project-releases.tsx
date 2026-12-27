import Download01Icon from "@hugeicons/core-free-icons/Download01Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { resolveRevision } from "$/reads";
import { type ReleaseView, projectRelease, projectReleases, releaseWikiBookmarks } from "$/releases";
import { WithAccount } from "@/components/shell/visiting";
import { ClosureDiffView } from "@/components/ci/closure-diff";
import { ClosureExplorer } from "@/components/ci/closure-explorer";
import { EmptyState } from "@/components/empty-state";
import { Markdown } from "@/components/markdown";
import { PageLinks } from "@/components/page-links";
import { Problem, settle } from "@/components/problem";
import { ACCENT_LINK, BackLink } from "@/components/text-links";
import { Time } from "@/components/time";
import { ReleaseForm, type RevisionPreview } from "@/components/release-form";
import { NixInstall } from "@/components/release-install";
import { ChangeWikiVersion } from "@/components/release-wiki";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { ChangeId } from "@/components/ui/change-id";
import { Collapsible, CollapsibleChevron, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import { SearchArea } from "@/components/shell/command-palette";
import { firstLine, formatSize, plural, shortId } from "@/lib/format";
import {
  changeHref,
  compareHref,
  projectCacheHref,
  projectHref,
  releaseDownloadHref,
  releaseHref,
  releaseWikiVersion,
  wikiHref,
  withSearch,
} from "@/lib/project-route";
import { cn } from "@/lib/utils";

function draftHref(path: string, tag: string): string {
  return withSearch(projectHref(path, "/releases/new"), new URLSearchParams({ draft: tag }));
}

/** Release notes link out only to absolute URLs, and show no images of the repository. */
const noRelative = () => null;

const PAGE_SIZE = 25;

/**
 * The Releases section: the first release of the page in full, the others folded, and a maintainer's
 * drafts. `query` (`?q=`) keeps the releases whose tag, title, or notes contain it.
 */
export async function ProjectReleases({ path, query, offset }: { path: string; query: string; offset: number }) {
  const [list, wikiBookmarks] = await Promise.all([
    settle(projectReleases(path, query, offset)),
    maintainersWikiBookmarks(path),
  ]);
  if ("failed" in list) return <Problem message={list.failed} />;
  const { latest } = list;
  const [first, ...older] = list.releases;
  const base = projectHref(path, "/releases");
  const pageHref = (offset: number) => {
    const params = new URLSearchParams();
    if (query) params.set("q", query);
    if (offset > 0) params.set("offset", String(offset));
    return withSearch(base, params);
  };
  const newRelease = projectHref(path, "/releases/new");
  return (
    <section aria-label="Releases" className="flex min-w-0 flex-col gap-5">
      <header className="flex min-w-0 items-start gap-3">
        <div className="flex min-w-0 flex-1 flex-col gap-1.5">
          <h1 className="font-display text-lead text-foreground">Releases</h1>
          {latest?.publishedAt && (
            <p className="text-caption text-muted-foreground">
              {list.total} {plural(list.total, "release")} ·{" "}
              <Time value={latest.publishedAt} format="narrow" prefix="latest" />
            </p>
          )}
        </div>
        {list.canMaintain && (
          <Button className="shrink-0 max-md:hidden" render={<a href={newRelease} />}>
            New release
          </Button>
        )}
      </header>
      <WithAccount otherwise={<SearchArea className="md:-order-1" />}>
        <SearchArea
          className="md:-order-1"
          list={{ noun: "releases", base, value: query, fields: {}, placeholder: "Filter releases by tag, title, or notes…", maxLength: 160 }}
        />
      </WithAccount>
      {list.drafts.length > 0 && <Drafts path={path} drafts={list.drafts} />}
      {list.total === 0 ? (
        <EmptyState title="No releases yet">
          {list.canMaintain
            ? "Publish a release to tag a change on trunk and offer its source archive for download."
            : "Releases appear here once a maintainer publishes one."}
        </EmptyState>
      ) : first === undefined ? (
        <EmptyState
          title="No matching releases"
          action={
            <Button size="sm" variant="secondary" render={<a href={base} />}>
              Clear search
            </Button>
          }
        >
          {query && `No release has “${query}” in its tag, title, or notes.`}
        </EmptyState>
      ) : (
        <div className="flex min-w-0 flex-col gap-3.5">
          <ReleaseCard path={path} release={first} latest={first.tag === latest?.tag} wikiBookmarks={wikiBookmarks} />
          {older.length > 0 && <OlderReleases path={path} releases={older} wikiBookmarks={wikiBookmarks} />}
        </div>
      )}
      <PageLinks
        label="Release pages"
        previous={offset > 0 ? pageHref(Math.max(0, offset - PAGE_SIZE)) : null}
        next={list.more ? pageHref(offset + PAGE_SIZE) : null}
      />
      {list.canMaintain && (
        <Button size="xl" className="w-full md:hidden" render={<a href={newRelease} />}>
          New release
        </Button>
      )}
    </section>
  );
}

/**
 * The bookmarks that the wiki version of a release can name, for a maintainer of a project with a
 * wiki, else `null`. A wiki that can't be read hides only the controls.
 */
async function maintainersWikiBookmarks(path: string): Promise<string[] | null> {
  const bookmarks = await settle(releaseWikiBookmarks(path));
  return bookmarks !== null && "failed" in bookmarks ? null : bookmarks;
}

/**
 * The wiki version that a release shows, which links to its docs, with a button to change it for a
 * maintainer (`bookmarks`). A release without one shows nothing to other readers.
 */
function ReleaseWiki({ path, release, bookmarks }: { path: string; release: ReleaseView; bookmarks: string[] | null }) {
  const { wiki, wikiCommit: commit } = release;
  if (wiki === null && bookmarks === null) return null;
  const docs = wiki !== null && commit !== null ? wikiHref(path, releaseWikiVersion(release.tag)) : null;
  return (
    <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1.5 text-caption">
      <p className="flex min-w-0 flex-wrap items-baseline gap-x-1 text-muted-foreground">
        <span>wiki</span>
        {wiki === null && <span>· no version</span>}
        {wiki?.kind === "bookmark" && (
          <>
            <span className="font-mono break-all text-foreground">{wiki.name}</span>
            <span aria-hidden>→</span>
          </>
        )}
        {wiki !== null && (
          <span className="font-mono">
            {commit ? shortId(commit.changeId) : wiki.kind === "change" && wiki.name ? shortId(wiki.name) : "not found"}
          </span>
        )}
        {commit && (
          <>
            <span aria-hidden>·</span>
            <a
              href={changeHref(`${path}+wiki`, commit.commitId)}
              className="font-mono hover:text-foreground hover:underline"
            >
              {shortId(commit.commitId)}
            </a>
          </>
        )}
        {wiki?.kind === "change" && <span>· fixed</span>}
      </p>
      {docs !== null && <a href={docs} className={ACCENT_LINK}>Read the wiki →</a>}
      {bookmarks && <ChangeWikiVersion path={path} tag={release.tag} wiki={wiki} bookmarks={bookmarks} />}
    </div>
  );
}

/**
 * A published release in full: its tag, title, commit, notes, changes since the one before, wiki
 * version, and downloads. With `wikiBookmarks` (see `maintainersWikiBookmarks`), the viewer can
 * change the wiki version.
 */
export function ReleaseCard({
  path,
  release,
  latest,
  folded = false,
  wikiBookmarks,
}: {
  path: string;
  release: ReleaseView;
  latest: boolean;
  /** One of the older releases of the list. */
  folded?: boolean;
  wikiBookmarks: string[] | null;
}) {
  const commit = release.commit;
  return (
    <Card className="min-w-0 gap-3 p-[18px]">
      <div className="flex min-w-0 flex-wrap items-baseline gap-x-2.5 gap-y-1">
        <h2 className="font-display text-lead break-all text-foreground">
          <a href={releaseHref(path, release.tag)} className="hover:underline">
            {release.tag}
          </a>
        </h2>
        {latest && (
          <Badge tone="accent" size="sm" className="font-bold">
            Latest
          </Badge>
        )}
        <p className="min-w-0 text-lead text-foreground">{release.title}</p>
      </div>
      <p className="flex min-w-0 flex-wrap items-baseline gap-x-1 text-caption text-muted-foreground">
        {release.publishedAt && <Time value={release.publishedAt} format="narrow" prefix="released" />}
        {release.author && <span>by {release.author}</span>}
        <span aria-hidden>·</span>
        <span>
          tag <span className="font-mono">{release.tag}</span>
        </span>
        {commit && (
          <>
            <span aria-hidden>→</span>
            <span className="font-mono">{shortId(commit.changeId)}</span>
            <span aria-hidden>·</span>
            <a href={changeHref(path, commit.commitId)} className="font-mono hover:text-foreground hover:underline">
              {shortId(commit.commitId)}
            </a>
          </>
        )}
        {release.signer && (
          <>
            <span aria-hidden>·</span>
            <span className="text-success" title={`Signed by ${release.signer}`}>
              ✓ signed
            </span>
          </>
        )}
        {release.reproducibility && (
          <>
            <span aria-hidden>·</span>
            <span
              className={release.reproducibility.allReproducible ? "text-success" : undefined}
              title={`Packages of this release that were rebuilt with the same result · signed by ${release.reproducibility.keyFingerprint}`}
            >
              {release.reproducibility.allReproducible ? "✓ reproducible" : "partly reproducible"} (
              {release.reproducibility.verifiedCount}/{release.reproducibility.totalCount})
            </span>
          </>
        )}
      </p>
      {release.notes && (
        <div className="text-label">
          <Markdown text={release.notes} resolveLink={noRelative} resolveImage={noRelative} />
        </div>
      )}
      {release.previous && commit && (
        <div className="flex min-w-0 flex-wrap items-center gap-1.5 text-caption">
          {release.previous.changes !== null && (
            <span className="text-muted-foreground">
              {release.previous.changes}
              {release.previous.more ? "+" : ""} {plural(release.previous.changes, "change")} since{" "}
              {release.previous.tag}
            </span>
          )}
          <WithAccount>
            <a
              href={compareHref(path, {
                from: release.previous.tag,
                to: release.tag,
                fromId: release.previous.commitId,
                toId: commit.commitId,
              })}
              className={ACCENT_LINK}
            >
              Compare with {release.previous.tag} →
            </a>
          </WithAccount>
        </div>
      )}
      <ReleaseWiki path={path} release={release} bookmarks={wikiBookmarks} />
      {release.downloads.length > 0 && <Downloads path={path} release={release} folded={folded} />}
      {(release.sbomSpdxName !== null ||
        release.sbomCyclonedxName !== null ||
        release.sbomMissing !== null ||
        release.reproducibility !== null) && (
        <div className="flex flex-wrap items-center gap-2 rounded-md border bg-card-muted px-3 py-2 text-caption">
          <span className="font-semibold text-foreground">Supply chain</span>
          {release.sbomSpdxName && (
            <a
              href={releaseDownloadHref(path, release.tag, release.sbomSpdxName)}
              download={release.sbomSpdxName}
              className="rounded border border-border bg-card px-2 py-0.5 font-mono text-foreground hover:underline"
            >
              SPDX 2.3 SBOM
            </a>
          )}
          {release.sbomCyclonedxName && (
            <a
              href={releaseDownloadHref(path, release.tag, release.sbomCyclonedxName)}
              download={release.sbomCyclonedxName}
              className="rounded border border-border bg-card px-2 py-0.5 font-mono text-foreground hover:underline"
            >
              CycloneDX 1.5 SBOM
            </a>
          )}
          {release.sbomMissing !== null && (
            <span className="text-muted-foreground">No SBOM: {release.sbomMissing}</span>
          )}
          {release.reproducibility && (
            <a
              href={releaseDownloadHref(path, release.tag, release.reproducibility.attestationName)}
              download={release.reproducibility.attestationName}
              className="rounded border border-success/40 bg-card px-2 py-0.5 font-mono text-success hover:underline"
              title={`Signed by server key ${release.reproducibility.keyFingerprint}`}
            >
              Signed reproducibility attestation
            </a>
          )}
        </div>
      )}
      {(() => {
        const pinnedPackages = release.downloads.filter((file) => file.storePath !== null);
        if (!release.hasFlake && pinnedPackages.length === 0) return null;
        return (
          <NixInstall
            href={
              release.hasFlake && release.downloads[0]
                ? releaseDownloadHref(path, release.tag, release.downloads[0].name)
                : null
            }
            cacheHref={projectCacheHref(path)}
            packages={pinnedPackages}
          />
        );
      })()}
    </Card>
  );
}

function DownloadChecksum({ sha256, name }: { sha256: string; name: string }) {
  return (
    <ChangeId
      id={sha256}
      prefixLength={0}
      aria-label={`Copy SHA-256 checksum for ${name}`}
      className={cn(
        "shrink-0 text-caption",
        // Grow toward the center of the row instead of past the right edge of the card.
        "[&_[data-slot=change-id-face]]:top-auto [&_[data-slot=change-id-face]]:-right-1",
        "[&_[data-slot=change-id-face]]:-bottom-0.5 [&_[data-slot=change-id-face]]:left-auto",
        "[&_[data-slot=change-id-face]]:max-w-[calc(100vw-6rem)]",
        // Don't wrap while the tail's reveal animation is still at zero width.
        "max-md:[&_[data-slot=change-id-tail]]:transition-none",
        "max-md:[&:is(:hover,:focus-visible,[data-copied])_[data-slot=change-id-tail]]:whitespace-normal",
        "max-md:[&_[data-slot=change-id-tail]]:break-all",
      )}
    />
  );
}

/**
 * A table on wider screens; on a phone, one row per file with its facts below its name. The closure
 * changes of a `folded` release are only on its own page.
 */
function Downloads({ path, release, folded }: { path: string; release: ReleaseView; folded: boolean }) {
  const files = release.downloads.map((file) => ({ ...file, href: releaseDownloadHref(path, release.tag, file.name) }));
  const diffs = files.filter((file) => file.closureDiff !== null);
  return (
    <div className="flex min-w-0 flex-col gap-3">
      <h3 className="text-label font-bold text-foreground">Downloads</h3>
      <ul className="divide-y divide-border rounded-md border bg-card md:hidden">
        {files.map((file) => (
          <li key={file.name} className="px-3 py-2.5 text-caption">
            <a
              href={file.href}
              download={file.name}
              className="flex min-w-0 items-center justify-between gap-3 font-mono font-medium text-foreground hover:underline"
            >
              <span className="min-w-0 break-all">{file.name}</span>
              <HugeiconsIcon icon={Download01Icon} strokeWidth={1.5} className="size-4 shrink-0" aria-hidden />
            </a>
            <div className="mt-0.5 flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1 text-muted-foreground">
              <span>{file.system} · {formatSize(file.size)}</span>
              <span className="inline-flex items-baseline gap-1.5">
                SHA-256 <DownloadChecksum sha256={file.sha256} name={file.name} />
              </span>
            </div>
          </li>
        ))}
      </ul>
      <div className="hidden overflow-x-auto rounded-md border bg-card md:block">
        <table className="w-full border-collapse text-caption">
          <thead className="bg-secondary text-start text-foreground">
            <tr className="border-b">
              <th scope="col" className="h-9 px-3.5 text-start font-normal">
                File
              </th>
              <th scope="col" className="w-[150px] px-3 text-start font-normal">
                System
              </th>
              <th scope="col" className="w-[80px] px-3 text-start font-normal">
                Size
              </th>
              <th scope="col" className="px-3 text-end font-normal">
                SHA-256
              </th>
              <th scope="col" className="w-[42px] px-3.5">
                <span className="sr-only">Download</span>
              </th>
            </tr>
          </thead>
          <tbody className="[&_tr:last-child]:border-0">
            {files.map((file) => (
              <tr key={file.name} className="h-10 border-b hover:bg-secondary/50">
                <td className="px-3.5 font-mono font-medium text-foreground">
                  <a href={file.href} download={file.name} className="break-all hover:underline">
                    {file.name}
                  </a>
                </td>
                <td className="px-3 text-muted-foreground">{file.system}</td>
                <td className="px-3 text-foreground">{formatSize(file.size)}</td>
                <td className="px-3 text-end">
                  <DownloadChecksum sha256={file.sha256} name={file.name} />
                </td>
                <td className="px-3.5 text-end">
                  <a
                    href={file.href}
                    download={file.name}
                    aria-label={`Download ${file.name}`}
                    className="inline-flex align-middle text-muted-foreground hover:text-accent"
                  >
                    <HugeiconsIcon icon={Download01Icon} strokeWidth={1.5} className="size-4" aria-hidden />
                  </a>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {diffs.length > 0 && release.previous && (
        <div className="flex min-w-0 flex-col gap-1.5">
          <h4 className="text-caption font-semibold text-muted-foreground">
            Closure changes since {release.previous.tag}
          </h4>
          {diffs.map((file) => (
            <ClosureDiffView
              key={file.name}
              diff={file.closureDiff!}
              label={`${file.label} (${file.system})`}
            />
          ))}
        </div>
      )}
      {folded && release.previous && files.some((file) => file.storePath !== null) && (
        <a href={releaseHref(path, release.tag)} className={cn(ACCENT_LINK, "self-start text-caption")}>
          Closure changes since {release.previous.tag} →
        </a>
      )}
      {release.commit &&
        files.some((file) => file.storePath !== null) && (
          // Reading a closure needs an account. It loads when its section opens.
          <WithAccount>
            <div className="flex min-w-0 flex-col gap-1.5">
              {files
                .filter((file) => file.storePath !== null)
                .map((file) => (
                  <Collapsible key={`closure-${file.name}`} className="text-caption">
                    <CollapsibleTrigger className="focus-ring flex items-center gap-1 rounded-sm text-start text-muted-foreground outline-transparent hover:text-foreground focus-visible:outline-ring">
                      <CollapsibleChevron />
                      <span className="min-w-0 wrap-anywhere">
                        Inspect runtime closure of <span className="font-mono">{file.label}</span> ({file.system})
                      </span>
                    </CollapsibleTrigger>
                    <CollapsibleContent>
                      <div className="pt-1.5">
                        <ClosureExplorer
                          path={path}
                          commit={release.commit!.commitId}
                          attr={file.label}
                          system={file.system}
                          storePath={file.storePath}
                        />
                      </div>
                    </CollapsibleContent>
                  </Collapsible>
                ))}
            </div>
          </WithAccount>
        )}
    </div>
  );
}

function OlderReleases({
  path,
  releases,
  wikiBookmarks,
}: {
  path: string;
  releases: ReleaseView[];
  wikiBookmarks: string[] | null;
}) {
  return (
    <Card className="gap-0 overflow-hidden p-0">
      <h2 className="border-b bg-background px-3.5 py-2 text-caption font-bold text-foreground">Older releases</h2>
      <ul className="divide-y divide-border">
        {releases.map((release) => (
          <li key={release.id}>
            <Collapsible>
              <CollapsibleTrigger
                className={cn(
                  "flex w-full min-w-0 items-center gap-3 px-3.5 py-2.5 text-start",
                  "hover:bg-secondary/50 focus-ring outline-transparent focus-visible:outline-ring",
                )}
              >
                <span
                  aria-hidden
                  className="text-caption font-bold text-muted-foreground transition-[rotate] duration-base group-data-panel-open/collapsible-trigger:rotate-90"
                >
                  ▸
                </span>
                <span className="w-[60px] shrink-0 truncate font-mono text-label font-bold text-foreground">
                  {release.tag}
                </span>
                <span className="min-w-0 flex-1 truncate text-label text-foreground">{release.title}</span>
                {release.publishedAt && (
                  <span className="shrink-0 text-caption text-muted-foreground">
                    <Time value={release.publishedAt} format="narrow" />
                  </span>
                )}
              </CollapsibleTrigger>
              <CollapsibleContent>
                <div className="border-t bg-background p-3">
                  <ReleaseCard path={path} release={release} latest={false} folded wikiBookmarks={wikiBookmarks} />
                </div>
              </CollapsibleContent>
            </Collapsible>
          </li>
        ))}
      </ul>
    </Card>
  );
}

function Drafts({ path, drafts }: { path: string; drafts: ReleaseView[] }) {
  return (
    <Card className="gap-0 overflow-hidden p-0">
      <h2 className="border-b bg-background px-3.5 py-2 text-caption font-bold text-foreground">Drafts</h2>
      <ul className="divide-y divide-border">
        {drafts.map((draft) => (
          <li key={draft.id}>
            <a
              href={draftHref(path, draft.tag)}
              className="flex min-w-0 items-center gap-3 px-3.5 py-2.5 hover:bg-secondary/50 focus-ring"
            >
              <Badge size="sm">Draft</Badge>
              <span className="shrink-0 font-mono text-label font-bold text-foreground">{draft.tag}</span>
              <span className="min-w-0 flex-1 truncate text-label text-foreground">{draft.title}</span>
              <span className="shrink-0 text-caption text-muted-foreground">
                <Time value={draft.updatedAt} format="narrow" prefix="edited" />
              </span>
            </a>
          </li>
        ))}
      </ul>
    </Card>
  );
}

export async function ProjectRelease({ path, tag }: { path: string; tag: string }) {
  const [release, wikiBookmarks] = await Promise.all([
    settle(projectRelease(path, tag)),
    maintainersWikiBookmarks(path),
  ]);
  if (release !== null && "failed" in release) return <Problem message={release.failed} />;
  return (
    <section aria-label={`Release ${tag}`} className="flex min-w-0 flex-col gap-2.5">
      <BackLink href={projectHref(path, "/releases")}>← Releases</BackLink>
      {release === null ? (
        <EmptyState title={`No release ${tag}`}>This project has no published release with that tag.</EmptyState>
      ) : release.state === "draft" ? (
        <EmptyState
          title={`${release.tag} is a draft`}
          action={
            <Button size="sm" variant="secondary" render={<a href={draftHref(path, release.tag)} />}>
              Edit the draft
            </Button>
          }
        >
          It has no tag or downloads until it is published.
        </EmptyState>
      ) : (
        <ReleaseCard path={path} release={release} latest={false} wikiBookmarks={wikiBookmarks} />
      )}
    </section>
  );
}

/** The commit that `revision` names now, for the form's preview; `null` when it names none. */
async function preview(path: string, revision: string): Promise<RevisionPreview | null> {
  try {
    const { commit } = await resolveRevision(path, revision);
    return {
      revision,
      changeId: commit.changeId,
      changePrefixLen: commit.changePrefixLen,
      description: firstLine(commit),
      conflicted: commit.conflicted,
    };
  } catch {
    return null;
  }
}

/** The New release page, or the form of the draft `draftTag`. Only maintainers write releases. */
export async function NewRelease({ path, draftTag }: { path: string; draftTag: string | null }) {
  const [list, wikiBookmarks] = await Promise.all([settle(projectReleases(path, "", 0)), settle(releaseWikiBookmarks(path))]);
  if ("failed" in list) return <Problem message={list.failed} />;
  if (wikiBookmarks !== null && "failed" in wikiBookmarks) return <Problem message={wikiBookmarks.failed} />;
  const draft = draftTag === null ? null : (list.drafts.find((item) => item.tag === draftTag) ?? null);
  const back = <BackLink href={projectHref(path, "/releases")}>← Releases</BackLink>;
  if (!list.canMaintain || (draftTag !== null && draft === null)) {
    return (
      <section aria-label="New release" className="flex min-w-0 flex-col gap-2.5">
        {back}
        <EmptyState title={list.canMaintain ? `No draft ${draftTag}` : "Only maintainers publish releases"}>
          {list.canMaintain ? "The draft was published or deleted." : "Ask a maintainer of this project to publish a release."}
        </EmptyState>
      </section>
    );
  }
  const revision = draft?.revision ?? "trunk()";
  return (
    <section aria-label={draft ? `Draft ${draft.tag}` : "New release"} className="flex min-w-0 flex-col gap-2.5">
      {back}
      <h1 className="font-display text-lead text-foreground">{draft ? `Draft ${draft.tag}` : "New release"}</h1>
      <ReleaseForm
        path={path}
        draft={
          draft && {
            tag: draft.tag,
            title: draft.title,
            notes: draft.notes,
            revision: draft.revision,
            packages: draft.builds.map((build) => ({ attr: build.attr, system: build.system })),
            wiki: draft.wiki,
          }
        }
        lastTag={list.latest?.tag ?? null}
        preview={await preview(path, revision)}
        wikiBookmarks={wikiBookmarks}
      />
    </section>
  );
}
