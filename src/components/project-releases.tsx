import Download01Icon from "@hugeicons/core-free-icons/Download01Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { resolveRevision } from "$/reads";
import { type ReleaseList, type ReleaseView, projectRelease, projectReleases } from "$/releases";
import { Markdown } from "@/components/markdown";
import { Problem, errorMessage } from "@/components/problem";
import { Age } from "@/components/project-overview";
import { ReleaseForm, type RevisionPreview } from "@/components/release-form";
import { NixInstall } from "@/components/release-install";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { ChangeId } from "@/components/ui/change-id";
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { SearchArea } from "@/components/shell/command-palette";
import { changeHref, compareHref, projectCacheHref, projectHref, releaseDownloadHref, releaseHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

const LINK = "font-bold text-accent hover:text-accent-hover";

/** Release notes link out only to absolute URLs, and show no images of the repository. */
const noRelative = () => null;

/**
 * The Releases section: the latest release in full, the older ones folded, and a maintainer's
 * drafts. `query` (`?q=`) keeps the releases whose tag, title, or notes contain it.
 */
export async function ProjectReleases({ path, query }: { path: string; query: string }) {
  let list: ReleaseList;
  try {
    list = await projectReleases(path);
  } catch (error) {
    return <Problem message={errorMessage(error)} />;
  }
  const needle = query.trim().toLowerCase();
  const matches = needle
    ? list.releases.filter((release) =>
      [release.tag, release.title, release.notes].some((text) => text.toLowerCase().includes(needle)),
    )
    : list.releases;
  const latest = list.releases[0];
  const [first, ...older] = matches;
  const newRelease = projectHref(path, "/releases/new");
  // A phone puts the heading above the search and the New release button at the bottom.
  return (
    <section aria-label="Releases" className="flex min-w-0 flex-col gap-5">
      <header className="flex min-w-0 items-start gap-3">
        <div className="flex min-w-0 flex-1 flex-col gap-1.5">
          <h1 className="font-display text-lead text-foreground">Releases</h1>
          <p className="text-label text-foreground">
            Each release tags a change on trunk. Its source archive is built from the tagged tree when it is published.
          </p>
          {latest?.publishedAt && (
            <p className="text-caption text-muted-foreground">
              {list.total === 1 ? "1 release" : `${list.total} releases`} ·{" "}
              <Age timestamp={latest.publishedAt} prefix="latest" />
            </p>
          )}
        </div>
        {list.canMaintain && (
          <Button className="shrink-0 max-md:hidden" render={<a href={newRelease} />}>
            New release
          </Button>
        )}
      </header>
      <SearchArea
        className="md:-order-1"
        list={{ noun: "releases", base: projectHref(path, "/releases"), value: query, fields: {}, placeholder: "Filter releases by tag, title, or notes…", maxLength: 160 }}
      />
      {list.drafts.length > 0 && <Drafts path={path} drafts={list.drafts} />}
      {list.releases.length === 0 ? (
        <Empty className="border border-dashed border-border bg-card">
          <EmptyHeader>
            <EmptyTitle>No releases yet</EmptyTitle>
            <EmptyDescription>
              {list.canMaintain
                ? "Publish a release to tag a change on trunk and offer its source archive for download."
                : "Releases appear here once a maintainer publishes one."}
            </EmptyDescription>
          </EmptyHeader>
        </Empty>
      ) : first === undefined ? (
        <Empty className="border border-dashed border-border bg-card">
          <EmptyHeader>
            <EmptyTitle>No matching releases</EmptyTitle>
            <EmptyDescription>No release has “{query.trim()}” in its tag, title, or notes.</EmptyDescription>
          </EmptyHeader>
          <Button size="sm" variant="secondary" render={<a href={projectHref(path, "/releases")} />}>
            Clear search
          </Button>
        </Empty>
      ) : (
        <div className="flex min-w-0 flex-col gap-3.5">
          <ReleaseCard path={path} release={first} latest={first.id === latest?.id} />
          {older.length > 0 && <OlderReleases path={path} releases={older} />}
        </div>
      )}
      {list.canMaintain && (
        <Button size="xl" className="w-full md:hidden" render={<a href={newRelease} />}>
          New release
        </Button>
      )}
    </section>
  );
}

/** A published release in full: its tag, title, commit, notes, changes since the one before, and downloads. */
export function ReleaseCard({ path, release, latest }: { path: string; release: ReleaseView; latest: boolean }) {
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
        {release.publishedAt && <Age timestamp={release.publishedAt} prefix="released" />}
        {release.author && <span>by {release.author}</span>}
        <span aria-hidden>·</span>
        <span>
          tag <span className="font-mono">{release.tag}</span>
        </span>
        {commit && (
          <>
            <span aria-hidden>→</span>
            <span className="font-mono">{commit.changeId.slice(0, 8)}</span>
            <span aria-hidden>·</span>
            <a href={changeHref(path, commit.commitId)} className="font-mono hover:text-foreground hover:underline">
              {commit.commitId.slice(0, 7)}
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
      </p>
      {release.notes && (
        <div className="text-label">
          <Markdown text={release.notes} resolveLink={noRelative} resolveImage={noRelative} />
        </div>
      )}
      {release.previous && commit && (
        <p className="flex min-w-0 flex-wrap items-center gap-1.5 text-caption">
          {release.previous.changes !== null && (
            <span className="text-muted-foreground">
              · {release.previous.changes}
              {release.previous.more ? "+" : ""} {release.previous.changes === 1 ? "change" : "changes"} since{" "}
              {release.previous.tag}
            </span>
          )}
          <a
            href={compareHref(path, {
              from: release.previous.tag,
              to: release.tag,
              fromId: release.previous.commitId,
              toId: commit.commitId,
            })}
            className={LINK}
          >
            Compare with {release.previous.tag} →
          </a>
        </p>
      )}
      {release.downloads.length > 0 && <Downloads path={path} release={release} />}
      {release.hasFlake && release.downloads[0] && (
        <NixInstall
          href={releaseDownloadHref(path, release.tag, release.downloads[0].name)}
          cacheHref={projectCacheHref(path)}
          packages={release.downloads.filter((file) => file.storePath !== null)}
        />
      )}
    </Card>
  );
}

function formatSize(bytes: number): string {
  if (bytes < 1000) return `${bytes} B`;
  const units = ["kB", "MB", "GB"];
  let value = bytes / 1000;
  let unit = 0;
  while (value >= 1000 && unit < units.length - 1) {
    value /= 1000;
    unit += 1;
  }
  return `${value.toFixed(1)} ${units[unit]}`;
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

/** A table on wider screens; on a phone, one row per file with its facts below its name. */
function Downloads({ path, release }: { path: string; release: ReleaseView }) {
  const files = release.downloads.map((file) => ({ ...file, href: releaseDownloadHref(path, release.tag, file.name) }));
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
    </div>
  );
}

/** The releases before the first shown, each folded into a row that opens to its card. */
function OlderReleases({ path, releases }: { path: string; releases: ReleaseView[] }) {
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
                    <Age timestamp={release.publishedAt} />
                  </span>
                )}
              </CollapsibleTrigger>
              <CollapsibleContent>
                <div className="border-t bg-background p-3">
                  <ReleaseCard path={path} release={release} latest={false} />
                </div>
              </CollapsibleContent>
            </Collapsible>
          </li>
        ))}
      </ul>
    </Card>
  );
}

/** A maintainer's drafts, each opening in the release form. */
function Drafts({ path, drafts }: { path: string; drafts: ReleaseView[] }) {
  return (
    <Card className="gap-0 overflow-hidden p-0">
      <h2 className="border-b bg-background px-3.5 py-2 text-caption font-bold text-foreground">Drafts</h2>
      <ul className="divide-y divide-border">
        {drafts.map((draft) => (
          <li key={draft.id}>
            <a
              href={`${projectHref(path, "/releases/new")}?${new URLSearchParams({ draft: draft.tag })}`}
              className="flex min-w-0 items-center gap-3 px-3.5 py-2.5 hover:bg-secondary/50 focus-ring"
            >
              <Badge size="sm">Draft</Badge>
              <span className="shrink-0 font-mono text-label font-bold text-foreground">{draft.tag}</span>
              <span className="min-w-0 flex-1 truncate text-label text-foreground">{draft.title}</span>
              <span className="shrink-0 text-caption text-muted-foreground">
                <Age timestamp={draft.updatedAt} prefix="edited" />
              </span>
            </a>
          </li>
        ))}
      </ul>
    </Card>
  );
}

/** One release on its own page: `/{owner}/{project}/releases/{tag}`. */
export async function ProjectRelease({ path, tag }: { path: string; tag: string }) {
  let release: ReleaseView | null;
  try {
    release = await projectRelease(path, tag);
  } catch (error) {
    return <Problem message={errorMessage(error)} />;
  }
  return (
    <section aria-label={`Release ${tag}`} className="flex min-w-0 flex-col gap-2.5">
      <a href={projectHref(path, "/releases")} className="w-fit text-caption font-bold text-muted-foreground hover:text-foreground">
        ← Releases
      </a>
      {release === null ? (
        <Empty className="border border-dashed border-border bg-card">
          <EmptyHeader>
            <EmptyTitle>No release {tag}</EmptyTitle>
            <EmptyDescription>This project has no published release with that tag.</EmptyDescription>
          </EmptyHeader>
        </Empty>
      ) : release.state === "draft" ? (
        <Empty className="border border-dashed border-border bg-card">
          <EmptyHeader>
            <EmptyTitle>{release.tag} is a draft</EmptyTitle>
            <EmptyDescription>It has no tag or downloads until it is published.</EmptyDescription>
          </EmptyHeader>
          <Button
            size="sm"
            variant="secondary"
            render={<a href={`${projectHref(path, "/releases/new")}?${new URLSearchParams({ draft: release.tag })}`} />}
          >
            Edit the draft
          </Button>
        </Empty>
      ) : (
        <ReleaseCard path={path} release={release} latest={false} />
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
      description: commit.description.split("\n")[0] ?? "",
      conflicted: commit.conflicted,
    };
  } catch {
    return null;
  }
}

/** The New release page, or the form of the draft `draftTag`. Only maintainers write releases. */
export async function NewRelease({ path, draftTag }: { path: string; draftTag: string | null }) {
  let list: ReleaseList;
  try {
    list = await projectReleases(path);
  } catch (error) {
    return <Problem message={errorMessage(error)} />;
  }
  const draft = draftTag === null ? null : (list.drafts.find((item) => item.tag === draftTag) ?? null);
  const back = (
    <a href={projectHref(path, "/releases")} className="w-fit text-caption font-bold text-muted-foreground hover:text-foreground">
      ← Releases
    </a>
  );
  if (!list.canMaintain || (draftTag !== null && draft === null)) {
    return (
      <section aria-label="New release" className="flex min-w-0 flex-col gap-2.5">
        {back}
        <Empty className="border border-dashed border-border bg-card">
          <EmptyHeader>
            <EmptyTitle>{list.canMaintain ? `No draft ${draftTag}` : "Only maintainers publish releases"}</EmptyTitle>
            <EmptyDescription>
              {list.canMaintain
                ? "The draft was published or deleted."
                : "Ask a maintainer of this project to publish a release."}
            </EmptyDescription>
          </EmptyHeader>
        </Empty>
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
          }
        }
        lastTag={list.releases[0]?.tag ?? null}
        preview={await preview(path, revision)}
      />
    </section>
  );
}
