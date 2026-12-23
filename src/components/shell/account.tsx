"use client";

import * as React from "react";
import { useForm } from "@treatjs/react";
import { signOut } from "$/auth";
import type { ShellViewer } from "$/viewer";

import { useSignOut } from "@/components/sign-out";
import { SingleToggleGroup } from "@/components/ui/single-toggle-group";
import { Avatar, AvatarFallback, AvatarImage } from "@/components/ui/avatar";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuItem,
  DropdownMenuItemDescription,
  DropdownMenuLabel,
  DropdownMenuLinkItem,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Separator } from "@/components/ui/separator";
import { useTheme } from "@/components/ui/theme-switcher";
import { ViewerContext } from "@/components/wiki/drafts";

import { siteLinks } from "./links";
import { MenuSheetRow, MenuSheetSection } from "./menu-sheet";
import { useSignInHref } from "./visiting";

type AccountSection = {
  label: string;
  items: { label: string; href: string; count?: number }[];
};

/** The account entries of the viewer, which the dropdown, the phone sheet, and the site palette render. */
export function accountSections(viewer: ShellViewer): AccountSection[] {
  return [
    {
      label: "You",
      items: [
        { label: "Your projects", href: siteLinks.home },
        { label: "Your proposals", href: siteLinks.proposals, count: viewer.openProposals },
        { label: "Assigned issues", href: siteLinks.assignedIssues, count: viewer.assignedIssues },
      ],
    },
    {
      label: "Account",
      items: [
        { label: "Settings", href: siteLinks.settings },
        { label: "Keys & access tokens", href: siteLinks.keys },
        { label: "Sessions", href: siteLinks.sessions },
        ...(viewer.isAdmin ? [{ label: "Invite contributors", href: siteLinks.inviteContributors }] : []),
      ],
    },
    {
      label: "Create",
      items: [{ label: "New repository", href: siteLinks.newRepository }],
    },
  ];
}

const SignOutContext = React.createContext<(() => void) | null>(null);

/** The button of the header that opens the menu with the account: the avatar, or on phones the ☰. */
function shownMenu(): HTMLElement | null {
  const buttons = document.querySelectorAll<HTMLElement>("[data-account-menu]");
  return Array.from(buttons).find((button) => button.getClientRects().length > 0) ?? null;
}

function useSignOutNow() {
  const signOutNow = React.useContext(SignOutContext);
  if (signOutNow === null) throw new Error("the account controls render inside an AccountProvider");
  return signOutNow;
}

/**
 * Holds the one sign-out form of a shell. The menus that submit it unmount when they close, so
 * the form lives here, outside them, and they call `signOut`. It also tells the page whose
 * unsaved text it may show. `viewer` is `null` for a visitor, and until the browser knows better; the
 * page stays mounted when that changes.
 */
export function AccountProvider({ viewer, children }: { viewer: ShellViewer | null; children: React.ReactNode }) {
  const form = useForm(signOut);
  const { signOut: signOutNow, question } = useSignOut(() => form.submit(), shownMenu);

  return (
    <SignOutContext value={signOutNow}>
      {viewer && (
        <form {...form.props} hidden>
          {form.hidden}
        </form>
      )}
      <ViewerContext value={viewer?.id ?? null}>{children}</ViewerContext>
      {question}
    </SignOutContext>
  );
}

function ViewerAvatar({ viewer, className }: { viewer: ShellViewer; className?: string }) {
  return (
    <Avatar className={className}>
      {viewer.avatarUrl != null && <AvatarImage src={viewer.avatarUrl} alt="" />}
      <AvatarFallback>{viewer.displayName.slice(0, 1) || viewer.username.slice(0, 1)}</AvatarFallback>
    </Avatar>
  );
}

type ThemeChoice = "system" | "light" | "dark";

const THEME_CHOICES: readonly (readonly [ThemeChoice, string])[] = [["system", "System"], ["light", "Light"], ["dark", "Dark"]];

/** The stored theme as a choice, or none before hydration, when the provider can't know it. */
function useThemeChoice() {
  const { override, systemTheme, mounted, setPreference } = useTheme();
  const choice: ThemeChoice = override ?? "system";
  return {
    choice: mounted ? choice : undefined,
    systemTheme: mounted ? systemTheme : undefined,
    choose: (choice: ThemeChoice) => setPreference(choice === "system" ? null : choice),
  };
}

/**
 * The menu's theme choice: follow the system, or keep light or dark. It stays open on a pick, so
 * the page changes behind it. The menu only opens after hydration, so a row is always picked.
 */
function ThemeMenuChoice() {
  const { choice, systemTheme, choose } = useThemeChoice();
  return (
    <DropdownMenuRadioGroup value={choice} onValueChange={(value) => {
      const picked = THEME_CHOICES.find(([option]) => option === value);
      if (picked) choose(picked[0]);
    }}>
      <DropdownMenuLabel>Theme</DropdownMenuLabel>
      {THEME_CHOICES.map(([value, label]) => (
        <DropdownMenuRadioItem
          key={value}
          value={value}
          // The System row's description would run into its name ("SystemLight").
          aria-label={value === "system" && systemTheme ? `System (${systemTheme})` : undefined}
          className="justify-between"
        >
          {label}
          {value === "system" && systemTheme && (
            <DropdownMenuItemDescription>{THEME_CHOICES.find(([option]) => option === systemTheme)?.[1]}</DropdownMenuItemDescription>
          )}
        </DropdownMenuRadioItem>
      ))}
    </DropdownMenuRadioGroup>
  );
}

function ThemeSheetChoice() {
  const { choice, choose } = useThemeChoice();
  return (
    <div className="border-b border-border pt-1 pb-3">
      <SingleToggleGroup label="Theme" options={THEME_CHOICES} value={choice} onValueChange={choose}
        className="w-full" itemClassName="flex-1" />
    </div>
  );
}

export function AccountMenu({ viewer }: { viewer: ShellViewer }) {
  const signOutNow = useSignOutNow();

  return (
    <>
      <Separator orientation="vertical" className="mx-1.5 h-6 data-[orientation=vertical]:self-center" />
      <DropdownMenu>
        <DropdownMenuTrigger
          render={
            <Button
              variant="ghost"
              size="icon-xl"
              className="rounded-full"
              data-account-menu
              aria-label={`Account: ${viewer.displayName || viewer.username}`}
            />
          }
        >
          <ViewerAvatar viewer={viewer} className="size-full" />
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end" className="w-65">
          <DropdownMenuLinkItem href={siteLinks.profile(viewer.username)} className="gap-2.5 p-2">
            <ViewerAvatar viewer={viewer} />
            <span className="flex min-w-0 flex-col">
              <span className="truncate font-bold">{viewer.displayName || viewer.username}</span>
              <DropdownMenuItemDescription>@{viewer.username}</DropdownMenuItemDescription>
            </span>
          </DropdownMenuLinkItem>
          {accountSections(viewer).map((section) => (
            <React.Fragment key={section.label}>
              <DropdownMenuSeparator />
              <DropdownMenuGroup>
                <DropdownMenuLabel>{section.label}</DropdownMenuLabel>
                {section.items.map((item) => (
                  <DropdownMenuLinkItem key={item.href} href={item.href} className="justify-between">
                    {item.label}
                    {item.count !== undefined && (
                      <Badge tone="neutral" size="sm" className="tabular-nums">
                        {item.count}
                      </Badge>
                    )}
                  </DropdownMenuLinkItem>
                ))}
              </DropdownMenuGroup>
            </React.Fragment>
          ))}
          <DropdownMenuSeparator />
          <ThemeMenuChoice />
          <DropdownMenuSeparator />
          <DropdownMenuItem onClick={signOutNow}>Sign out</DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
    </>
  );
}

/** What a visitor without an account has in place of the account menu, or its outline until it loads. */
export function SignInButton() {
  return (
    <>
      <Button variant="secondary" size="xl" className="account:hidden" render={<a href={useSignInHref()} />}>
        Sign in
      </Button>
      <span aria-hidden className="hidden items-center gap-2 account:flex">
        <Separator orientation="vertical" className="mx-1.5 h-6 data-[orientation=vertical]:self-center" />
        <span className="size-10 animate-pulse rounded-full bg-muted motion-reduce:animate-none" />
      </span>
    </>
  );
}

export function VisitorSheetSections() {
  return (
    <>
      <MenuSheetSection label="Theme">
        <ThemeSheetChoice />
      </MenuSheetSection>
      <div className="contents account:hidden">
        <MenuSheetRow title="Sign in" href={useSignInHref()} />
      </div>
    </>
  );
}

export function AccountSheetSections({ viewer }: { viewer: ShellViewer }) {
  const signOutNow = useSignOutNow();

  return (
    <>
      <MenuSheetRow
        title={viewer.displayName || viewer.username}
        description={`@${viewer.username}`}
        href={siteLinks.profile(viewer.username)}
        media={<ViewerAvatar viewer={viewer} />}
      />
      {accountSections(viewer).map((section) => (
        <MenuSheetSection key={section.label} label={section.label}>
          {section.items.map((item) => (
            <MenuSheetRow key={item.href} title={item.label} href={item.href} count={item.count} />
          ))}
        </MenuSheetSection>
      ))}
      <MenuSheetSection label="Theme">
        <ThemeSheetChoice />
      </MenuSheetSection>
      <MenuSheetRow title="Sign out" onSelect={signOutNow} />
    </>
  );
}
