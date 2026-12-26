"use client";

import * as React from "react";
import ArrowDown01Icon from "@hugeicons/core-free-icons/ArrowDown01Icon";
import MoreHorizontalIcon from "@hugeicons/core-free-icons/MoreHorizontalIcon";
import { HugeiconsIcon } from "@hugeicons/react";
import type { ProjectHeader } from "$/projects";
import type { ShellViewer } from "$/viewer";

import { prefetchPages } from "@/components/prefetch";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuItem,
  DropdownMenuItemDescription,
  DropdownMenuLabel,
  DropdownMenuLinkItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { copyWithToast } from "@/lib/clipboard";
import { type ProjectSection, projectHref } from "@/lib/project-route";

import { AccountProvider } from "./account";
import { CloneOptions, CloneSnippet, cloneCommand, cloneLabel, projectAddress, useProjectAddress } from "./clone";
import { CommandPaletteProvider, type PaletteGroup } from "./command-palette";
import { HomeLink, Identity, ShellFrame } from "./frame";
import { ShellHeader } from "./header";
import { LeaveProjectDialog } from "./leave-project";
import { MenuSheetRow, MenuSheetSection } from "./menu-sheet";
import { useOwnPage } from "./own-page";
import type { NavItem } from "./types";

/**
 * The shell of a project page: the project header and the command palette around the page.
 * `[owner]/[project]/layout.tsx` renders it, so it stays mounted while the sections change.
 */
export function ProjectShell({
  project,
  section,
  clonePath,
  viewer,
  children,
}: {
  project: ProjectHeader;
  /** The section of the page, or `null` for a page that the project lacks, such as its 404. */
  section: ProjectSection | null;
  /** The repository that the header offers to clone: the project's own, or its wiki's. */
  clonePath: string;
  /** `null` for a visitor without an account, who gets the sections open to everyone, and on a page that is the same for everybody. */
  viewer: ShellViewer | null;
  children: React.ReactNode;
}) {
  const { path, canMaintain, leavableId } = project;
  const [leaving, setLeaving] = React.useState(false);
  useOwnPage(viewer);
  const name = path.split("/").join(" / ");
  // Without a wiki, only those who can set one up see the tab.
  const visiting = viewer === null;
  const wiki = project.hasWiki || canMaintain;

  const navItems = React.useMemo<NavItem[]>(
    () => [
      { id: "overview", label: "Overview", href: projectHref(path) },
      {
        id: "issues",
        label: "Issues",
        href: projectHref(path, "/issues"),
        count: project.openIssues,
        countLabel: "open issues",
      },
      ...(wiki ? [{ id: "wiki", label: "Wiki", href: projectHref(path, "/wiki") }] : []),
      { id: "code", label: "Code", href: projectHref(path, "/code") },
      {
        id: "proposals",
        label: "Proposals",
        href: projectHref(path, "/proposals"),
        count: project.openProposals,
        countLabel: "open proposals",
      },
      { id: "flake", label: "Flake", href: projectHref(path, "/flake"), account: visiting },
    ],
    [path, visiting, wiki, project.openIssues, project.openProposals],
  );
  // A change's page belongs to the Code section; a scratch workbench belongs to Flake.
  const current = section === "changes" ? "code" : section === "scratch" ? "flake" : section;
  const active = navItems.some((item) => item.id === current) ? current : null;

  // The section roots, whose Flight output the browser fetches while idle so a click on the nav
  // renders at once (see `prefetch.ts`). Revision-pinned pages are left out: their reads are the
  // expensive ones, and a link to one carries its own revision.
  const prefetch = React.useMemo(
    () =>
      visiting ? [projectHref(path), projectHref(path, "/code"), projectHref(path, "/releases")] : [
        projectHref(path),
        projectHref(path, "/code"),
        projectHref(path, "/issues"),
        projectHref(path, "/proposals"),
        projectHref(path, "/releases"),
        projectHref(path, "/flake"),
        ...(wiki ? [projectHref(path, "/wiki")] : []),
      ],
    [path, visiting, wiki],
  );
  React.useEffect(() => prefetchPages(prefetch), [prefetch]);

  const actions = React.useMemo(
    () => ({
      releases: projectHref(path, "/releases"),
      createIssue: visiting ? null : { id: "create-issue", label: "Create issue…", href: projectHref(path, "/issues/new") },
      settings: canMaintain ? { id: "settings", label: "Project settings", href: projectHref(path, "/settings") } : null,
    }),
    [path, visiting, canMaintain],
  );

  const paletteGroups = React.useMemo<PaletteGroup[]>(
    () => [
      {
        heading: "Go to",
        items: [
          ...navItems.filter((item) => !item.account).map(({ id, label, href }) => ({ id, label, href })),
          { id: "releases", label: "Releases", href: actions.releases },
          ...(actions.settings ? [actions.settings] : []),
        ],
      },
      {
        heading: "Commands",
        inLists: true,
        items: [
          ...(actions.createIssue ? [actions.createIssue, { id: "compare", label: "Compare revisions…", href: projectHref(path, "/compare") }] : []),
          {
            id: "copy-clone-command",
            label: "Copy clone command",
            run: () => copyWithToast(cloneCommand(projectAddress(clonePath)), "Copied the clone command"),
          },
          {
            id: "copy-address",
            label: "Copy project address",
            run: () => copyWithToast(projectAddress(path), "Copied the project address"),
          },
        ],
      },
    ],
    [actions, navItems, path, clonePath],
  );

  const shell = (
      // Search needs an account, so the palette of a visitor has its own rows only.
      <CommandPaletteProvider groups={paletteGroups} projectPath={visiting ? undefined : path} hasWiki={!visiting && project.hasWiki} placeholder={visiting ? "Go to a page…" : project.hasWiki ? "Find an issue, proposal, wiki page, or command…" : "Find an issue, proposal, or command…"}>
        <ShellFrame
          header={
            <ShellHeader
              label="Project"
              nav={navItems}
              active={active}
              wide="xl"
              identity={(size) => <>
                <HomeLink size={size} />
                <Identity href={projectHref(path)} name={name} tagline={project.description} size={size} />
              </>}
              sheetTitle={name}
              sheet={<>
                <CloneSnippet path={clonePath} />
                <MenuSheetSection label="This project">
                  <MenuSheetRow title="Downloads" href={actions.releases} />
                  {actions.createIssue && <MenuSheetRow title={actions.createIssue.label} href={actions.createIssue.href} />}
                  {actions.settings && (
                    <MenuSheetRow title={actions.settings.label} description="Maintainers only" href={actions.settings.href} />
                  )}
                  {leavableId !== null && <MenuSheetRow title="Leave project…" onSelect={() => setLeaving(true)} />}
                </MenuSheetSection>
              </>}
              actions={<>
                <Button variant="primary" size="xl" render={<a href={actions.releases} />}>
                  Downloads
                </Button>
                <Popover>
                  <PopoverTrigger render={<Button variant="secondary" size="xl" />}>
                    Clone
                    <HugeiconsIcon icon={ArrowDown01Icon} strokeWidth={2} />
                  </PopoverTrigger>
                  <PopoverContent align="end" aria-label={cloneLabel(clonePath)} className="w-90 gap-0 p-1">
                    <CloneOptions path={clonePath} />
                  </PopoverContent>
                </Popover>
                <ProjectMenu path={path} createIssue={actions.createIssue} settings={actions.settings} onLeave={leavableId === null ? null : () => setLeaving(true)} />
              </>}
              viewer={viewer}
            />
          }
        >
          {children}
        </ShellFrame>
      </CommandPaletteProvider>
  );
  return (
    <AccountProvider viewer={viewer}>
      {shell}
      {/* The menus that open it unmount when they close. */}
      {leavableId !== null && <LeaveProjectDialog key={leavableId} path={path} projectId={leavableId} open={leaving} onOpenChange={setLeaving} />}
    </AccountProvider>
  );
}

type ShellLink = { label: string; href: string };

function ProjectMenu({ path, createIssue, settings, onLeave }: {
  path: string;
  createIssue: ShellLink | null;
  settings: ShellLink | null;
  /** `null` for a viewer who is no collaborator, and for the owner. */
  onLeave: (() => void) | null;
}) {
  return (
    <DropdownMenu>
      <DropdownMenuTrigger
        render={<Button variant="secondary" size="icon-xl" aria-label="More project actions" data-project-menu />}
      >
        <HugeiconsIcon icon={MoreHorizontalIcon} strokeWidth={2} />
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="w-90">
        {createIssue && (
          <>
            <DropdownMenuLinkItem href={createIssue.href}>
              <span className="flex flex-col">
                {createIssue.label}
                <DropdownMenuItemDescription>
                  Report a bug, request a feature, or ask a question
                </DropdownMenuItemDescription>
              </span>
            </DropdownMenuLinkItem>
            <DropdownMenuSeparator />
          </>
        )}
        <CopyAddressItem path={path} />
        {settings && (
          <>
            <DropdownMenuSeparator />
            <DropdownMenuGroup>
              <DropdownMenuLabel>Maintainer</DropdownMenuLabel>
              <DropdownMenuLinkItem href={settings.href}>{settings.label}</DropdownMenuLinkItem>
            </DropdownMenuGroup>
          </>
        )}
        {onLeave && (
          <>
            <DropdownMenuSeparator />
            <DropdownMenuItem onClick={onLeave}>Leave project…</DropdownMenuItem>
          </>
        )}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

function CopyAddressItem({ path }: { path: string }) {
  const address = useProjectAddress(path);
  if (address === null) return null;

  return (
    <DropdownMenuItem onClick={() => copyWithToast(address, "Copied the project address")}>
      <span className="flex min-w-0 flex-col">
        Copy project address
        <DropdownMenuItemDescription className="truncate">{address}</DropdownMenuItemDescription>
      </span>
    </DropdownMenuItem>
  );
}
