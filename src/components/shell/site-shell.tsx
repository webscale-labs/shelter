"use client";

import * as React from "react";
import type { ShellViewer } from "$/viewer";

import { Button } from "@/components/ui/button";
import { projectHref } from "@/lib/project-route";

import { AccountProvider, accountSections } from "./account";
import { useAccount } from "./account-store";
import { CommandPaletteProvider, type PaletteGroup } from "./command-palette";
import { Identity, ShellFrame } from "./frame";
import { ShellHeader } from "./header";
import { siteLinks } from "./links";
import type { NavItem } from "./types";

export type SiteSection = "projects" | "proposals" | "issues";

/**
 * The shell of the pages outside any one project. The root layout renders it, so the
 * site nav stays mounted between its pages.
 */
export function SiteShell({
  viewer: rendered,
  active,
  projects,
  children,
}: {
  /** `null` for a visitor without an account, who gets the public projects only. */
  viewer: ShellViewer | null;
  active: SiteSection | null;
  projects: readonly { path: string; description: string }[];
  children: React.ReactNode;
}) {
  const { viewer } = useAccount(rendered, null, false);
  const navItems = React.useMemo<NavItem[]>(
    () => [
      { id: "projects", label: "Projects", href: siteLinks.home },
      ...(viewer === null ? [] : [{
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
      }]),
    ],
    [viewer?.openProposals, viewer?.assignedIssues],
  );
  // Phones have room for the short label only.
  const phoneNavItems = React.useMemo(
    () => navItems.map((item) => (item.id === "issues" ? { ...item, label: "Issues" } : item)),
    [navItems],
  );

  const paletteGroups = React.useMemo<PaletteGroup[]>(
    () => [
      ...(viewer === null ? [] : accountSections(viewer)).map((section) => ({
        heading: section.label,
        items: section.items.map(({ label, href }) => ({ id: href, label, href })),
      })),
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
    [viewer, projects],
  );

  const shell = (
      <CommandPaletteProvider groups={paletteGroups} placeholder="Go to a project or page…">
        <ShellFrame
          header={
            <ShellHeader
              label="Site"
              nav={navItems}
              phoneNav={phoneNavItems}
              active={active}
              wide="lg"
              identity={(size) => <Identity href={siteLinks.home} name="shelter" tagline="give your code a good home" size={size} />}
              sheetTitle="Account"
              actions={
                viewer && <Button variant="primary" size="xl" render={<a href={siteLinks.newRepository} />}>
                  New repository
                </Button>
              }
              viewer={viewer}
            />
          }
        >
          {children}
        </ShellFrame>
      </CommandPaletteProvider>
  );
  return <AccountProvider viewer={viewer}>{shell}</AccountProvider>;
}
