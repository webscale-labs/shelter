"use client";

import * as React from "react";
import type { ShellViewer } from "$/viewer";

import { Button } from "@/components/ui/button";
import { projectHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

import { AccountMenu, AccountProvider, AccountSheetSections } from "./account";
import { CommandPaletteProvider, type PaletteGroup, SearchButton } from "./command-palette";
import { Identity, ShellFrame } from "./frame";
import { siteLinks } from "./links";
import { MenuSheet } from "./menu-sheet";
import { SectionNav } from "./section-nav";
import type { NavItem } from "./types";

export type SiteSection = "projects" | "proposals" | "issues";

/**
 * The shell of the signed-in pages outside any one project. The root layout renders it, so the
 * site nav stays mounted between its pages.
 */
export function SiteShell({
  viewer,
  active,
  projects,
  children,
}: {
  viewer: ShellViewer;
  active: SiteSection | null;
  /** The projects that the palette lists. */
  projects: readonly { path: string; description: string }[];
  children: React.ReactNode;
}) {
  const navItems = React.useMemo<NavItem[]>(
    () => [
      { id: "projects", label: "Projects", href: siteLinks.home },
      {
        id: "proposals",
        label: "Proposals",
        href: siteLinks.proposals,
        count: viewer.openProposals,
        countLabel: "open proposals",
      },
      {
        id: "issues",
        label: "Assigned issues",
        href: siteLinks.assignedIssues,
        count: viewer.assignedIssues,
        countLabel: "assigned issues",
      },
    ],
    [viewer.openProposals, viewer.assignedIssues],
  );
  // Phones have room for the short label only.
  const phoneNavItems = React.useMemo(
    () => navItems.map((item) => (item.id === "issues" ? { ...item, label: "Issues" } : item)),
    [navItems],
  );

  const paletteGroups = React.useMemo<PaletteGroup[]>(
    () => [
      {
        heading: "Go to",
        items: [
          { id: "home", label: "Your projects", href: siteLinks.home },
          { id: "proposals", label: "Your proposals", href: siteLinks.proposals },
          { id: "issues", label: "Assigned issues", href: siteLinks.assignedIssues },
          ...(viewer.isAdmin
            ? [{ id: "invites", label: "Invite contributors", href: siteLinks.inviteContributors }]
            : []),
        ],
      },
      {
        heading: "Projects",
        items: projects.map((project) => ({
          id: project.path,
          label: project.path,
          hint: project.description || undefined,
          href: projectHref(project.path),
        })),
      },
    ],
    [viewer.isAdmin, projects],
  );

  return (
    <AccountProvider>
      <CommandPaletteProvider groups={paletteGroups} placeholder="Go to a project or page…">
        <ShellFrame
          header={
            <>
              <header className="flex flex-col gap-3 md:hidden">
                <div className="flex items-center gap-2">
                  <div className="min-w-0 flex-1">
                    <Identity href={siteLinks.home} name="shelter" tagline="give your code a good home" size="sm" />
                  </div>
                  <SearchButton />
                  <MenuSheet title="Account">
                    <AccountSheetSections viewer={viewer} />
                  </MenuSheet>
                </div>
                <SectionNav
                  label="Site"
                  items={phoneNavItems}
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
                  "lg:grid-cols-[auto_auto_minmax(0,1fr)_auto] lg:[grid-template-areas:'identity_nav_._actions']",
                )}
              >
                <div className="min-w-0 [grid-area:identity]">
                  <Identity href={siteLinks.home} name="shelter" tagline="give your code a good home" size="lg" />
                </div>
                <SectionNav
                  label="Site"
                  items={navItems}
                  active={active}
                  size="xl"
                  className="[grid-area:nav]"
                  listClassName="w-full lg:w-fit"
                  // Equal segments on their own row; from `lg` the nav sits beside the name and hugs.
                  linkClassName="grow basis-0 lg:grow-0 lg:basis-auto"
                />
                <div className="flex items-center gap-2 [grid-area:actions]">
                  <Button variant="primary" size="xl" render={<a href={siteLinks.newRepository} />}>
                    New repository
                  </Button>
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
