"use client";

import type * as React from "react";
import type { ShellViewer } from "$/viewer";

import { cn } from "@/lib/utils";

import { AccountMenu, AccountSheetSections, SignInButton, VisitorSheetSections } from "./account";
import { SearchButton } from "./command-palette";
import { MenuSheet } from "./menu-sheet";
import { SectionNav } from "./section-nav";
import type { NavItem } from "./types";

// Below the `wide` breakpoint the nav takes a row of its own in equal segments; from it up, the
// nav sits beside the identity and hugs its links.
const WIDE_HEADER = {
  lg: {
    grid: "lg:grid-cols-[auto_auto_minmax(0,1fr)_auto] lg:[grid-template-areas:'identity_nav_._actions']",
    list: "w-full lg:w-fit",
    link: "grow basis-0 lg:grow-0 lg:basis-auto",
  },
  xl: {
    grid: "xl:grid-cols-[auto_auto_minmax(0,1fr)_auto] xl:[grid-template-areas:'identity_nav_._actions']",
    list: "w-full xl:w-fit",
    link: "grow basis-0 xl:grow-0 xl:basis-auto",
  },
} as const;

/**
 * The header of a shell: on phones a row of the identity, search, and the ☰ sheet above a scrolling
 * nav; from `md` up the identity, the nav, and the `actions` before the account menu.
 */
export function ShellHeader({ label, nav, phoneNav = nav, active, wide, identity, sheetTitle, sheet, actions, viewer }: {
  label: string;
  nav: readonly NavItem[];
  /** The nav of phones, whose labels may be shorter. */
  phoneNav?: readonly NavItem[];
  active: string | null;
  wide: keyof typeof WIDE_HEADER;
  identity: (size: "lg" | "sm") => React.ReactNode;
  sheetTitle: string;
  /** The rows of the ☰ sheet before the account's. */
  sheet?: React.ReactNode;
  actions: React.ReactNode;
  /** `null` for a visitor without an account. */
  viewer: ShellViewer | null;
}) {
  return (
    <>
      <header className="flex flex-col gap-3 md:hidden">
        <div className="flex items-center gap-2">
          <div className="flex min-w-0 flex-1 items-center gap-2.5">{identity("sm")}</div>
          <SearchButton />
          <MenuSheet title={sheetTitle}>
            {sheet}
            {viewer ? <AccountSheetSections viewer={viewer} /> : <VisitorSheetSections />}
          </MenuSheet>
        </div>
        <SectionNav label={label} items={phoneNav} active={active} size="lg" scroll plainCounts linkClassName="px-2" />
      </header>

      <header
        className={cn(
          "hidden items-center gap-x-7 gap-y-3.5 md:grid",
          "md:grid-cols-[minmax(0,1fr)_auto] md:[grid-template-areas:'identity_actions'_'nav_nav']",
          WIDE_HEADER[wide].grid,
        )}
      >
        <div className="flex min-w-0 items-center gap-3.5 [grid-area:identity]">{identity("lg")}</div>
        <SectionNav
          label={label}
          items={nav}
          active={active}
          size="xl"
          className="[grid-area:nav]"
          listClassName={WIDE_HEADER[wide].list}
          linkClassName={WIDE_HEADER[wide].link}
        />
        <div className="flex items-center gap-2 [grid-area:actions]">
          {actions}
          {viewer ? <AccountMenu viewer={viewer} /> : <SignInButton />}
        </div>
      </header>
    </>
  );
}
