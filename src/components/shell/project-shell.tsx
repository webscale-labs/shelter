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
import { type ProjectSection, projectHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

import { AccountMenu, AccountProvider, AccountSheetSections } from "./account";
import { CloneOptions, CloneSnippet, cloneCommand, copyWithToast, projectAddress, useProjectAddress } from "./clone";
import { CommandPaletteProvider, type PaletteGroup, SearchButton } from "./command-palette";
import { HomeLink, Identity, ShellFrame } from "./frame";
import { MenuSheet, MenuSheetRow, MenuSheetSection } from "./menu-sheet";
import { SectionNav } from "./section-nav";
import type { NavItem } from "./types";

/**
 * The shell of a project page: the project header and the command palette around the page.
 * `[owner]/[project]/layout.tsx` renders it, so it stays mounted while the sections change.
 */
export function ProjectShell({
  project,
  section,
  viewer,
  children,
}: {
  project: ProjectHeader;
  /** The section of the page, or `null` for a page that the project lacks, such as its 404. */
  section: ProjectSection | null;
  viewer: ShellViewer;
  children: React.ReactNode;
}) {
  const { path } = project;
  const name = path.split("/").join(" / ");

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
      { id: "code", label: "Code", href: projectHref(path, "/code") },
      {
        id: "proposals",
        label: "Proposals",
        href: projectHref(path, "/proposals"),
        count: project.openProposals,
        countLabel: "open proposals",
      },
      { id: "flake", label: "Flake", href: projectHref(path, "/flake") },
    ],
    [path, project.openIssues, project.openProposals],
  );
  // A change's page belongs to the Code section, whose rail and change rows link to it.
  const current = section === "changes" ? "code" : section;
  const active = navItems.some((item) => item.id === current) ? current : null;

  // The section roots, whose Flight output the browser fetches while idle so a click on the nav
  // renders at once (see `prefetch.ts`). Revision-pinned pages are left out: their reads are the
  // expensive ones, and a link to one carries its own revision.
  const prefetch = React.useMemo(
    () =>
      [
        projectHref(path),
        projectHref(path, "/code"),
        projectHref(path, "/issues"),
        projectHref(path, "/proposals"),
        projectHref(path, "/releases"),
        projectHref(path, "/flake"),
      ] as const,
    [path],
  );
  React.useEffect(() => prefetchPages(prefetch), [prefetch]);

  const paletteGroups = React.useMemo<PaletteGroup[]>(
    () => [
      {
        heading: "Go to",
        items: [
          ...navItems.map(({ id, label, href }) => ({ id, label, href })),
          { id: "releases", label: "Releases", href: projectHref(path, "/releases") },
          ...(project.canMaintain ? [{ id: "settings", label: "Project settings", href: projectHref(path, "/settings") }] : []),
        ],
      },
      {
        heading: "Commands",
        inLists: true,
        items: [
          { id: "create-issue", label: "Create issue…", href: projectHref(path, "/issues/new") },
          { id: "compare", label: "Compare revisions…", href: projectHref(path, "/compare") },
          {
            id: "copy-clone-command",
            label: "Copy clone command",
            run: () => copyWithToast(cloneCommand(projectAddress(path)), "Copied the clone command"),
          },
          {
            id: "copy-address",
            label: "Copy project address",
            run: () => copyWithToast(projectAddress(path), "Copied the project address"),
          },
        ],
      },
    ],
    [navItems, path, project.canMaintain],
  );

  return (
    <AccountProvider>
      <CommandPaletteProvider groups={paletteGroups} projectPath={path} placeholder="Find an issue, proposal, or command…">
        <ShellFrame
          header={
            <>
              <header className="flex flex-col gap-3 md:hidden">
                <div className="flex items-center gap-2">
                  <div className="flex min-w-0 flex-1 items-center gap-2.5">
                    <HomeLink size="sm" />
                    <Identity href={projectHref(path)} name={name} tagline={project.description} size="sm" />
                  </div>
                  <SearchButton />
                  <MenuSheet title={name}>
                    <CloneSnippet path={path} />
                    <MenuSheetSection label="This project">
                      <MenuSheetRow title="Downloads" href={projectHref(path, "/releases")} />
                      <MenuSheetRow title="Create issue…" href={projectHref(path, "/issues/new")} />
                      {project.canMaintain && (
                        <MenuSheetRow
                          title="Project settings"
                          description="Maintainers only"
                          href={projectHref(path, "/settings")}
                        />
                      )}
                    </MenuSheetSection>
                    <AccountSheetSections viewer={viewer} />
                  </MenuSheet>
                </div>
                <SectionNav
                  label="Project"
                  items={navItems}
                  active={active}
                  size="lg"
                  scroll
                  plainCounts
                  linkClassName="px-2"
                />
              </header>

              <header
                className={cn(
                  "hidden items-center gap-x-7 gap-y-3.5 md:grid",
                  "md:grid-cols-[minmax(0,1fr)_auto] md:[grid-template-areas:'identity_actions'_'nav_nav']",
                  "xl:grid-cols-[auto_auto_minmax(0,1fr)_auto] xl:[grid-template-areas:'identity_nav_._actions']",
                )}
              >
                <div className="flex min-w-0 items-center gap-3.5 [grid-area:identity]">
                  <HomeLink size="lg" />
                  <Identity href={projectHref(path)} name={name} tagline={project.description} size="lg" />
                </div>
                <SectionNav
                  label="Project"
                  items={navItems}
                  active={active}
                  size="xl"
                  className="[grid-area:nav]"
                  listClassName="w-full xl:w-fit"
                  // Equal segments on their own row; from `xl` the nav sits beside the name and hugs.
                  linkClassName="grow basis-0 xl:grow-0 xl:basis-auto"
                />
                <div className="flex items-center gap-2 [grid-area:actions]">
                  <Button variant="primary" size="xl" render={<a href={projectHref(path, "/releases")} />}>
                    Downloads
                  </Button>
                  <Popover>
                    <PopoverTrigger render={<Button variant="secondary" size="xl" />}>
                      Clone
                      <HugeiconsIcon icon={ArrowDown01Icon} strokeWidth={2} />
                    </PopoverTrigger>
                    <PopoverContent align="end" aria-label="Clone this project" className="w-90 gap-0 p-1">
                      <CloneOptions path={path} />
                    </PopoverContent>
                  </Popover>
                  <ProjectMenu path={path} canMaintain={project.canMaintain} />
                  <AccountMenu viewer={viewer} />
                </div>
              </header>
            </>
          }
        >
          {children}
        </ShellFrame>
      </CommandPaletteProvider>
    </AccountProvider>
  );
}

/** The ••• menu: project actions, and the maintainer's settings. */
function ProjectMenu({ path, canMaintain }: { path: string; canMaintain: boolean }) {
  return (
    <DropdownMenu>
      <DropdownMenuTrigger
        render={<Button variant="secondary" size="icon-xl" aria-label="More project actions" />}
      >
        <HugeiconsIcon icon={MoreHorizontalIcon} strokeWidth={2} />
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="w-90">
        <DropdownMenuLinkItem href={projectHref(path, "/issues/new")}>
          <span className="flex flex-col">
            Create issue…
            <DropdownMenuItemDescription>
              Report a bug, request a feature, or ask a question
            </DropdownMenuItemDescription>
          </span>
        </DropdownMenuLinkItem>
        <DropdownMenuSeparator />
        <CopyAddressItem path={path} />
        {canMaintain && (
          <>
            <DropdownMenuSeparator />
            <DropdownMenuGroup>
              <DropdownMenuLabel>Maintainer</DropdownMenuLabel>
              <DropdownMenuLinkItem href={projectHref(path, "/settings")}>Project settings</DropdownMenuLinkItem>
            </DropdownMenuGroup>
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
