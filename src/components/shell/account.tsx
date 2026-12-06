"use client";

import * as React from "react";
import { useForm } from "@treatjs/react";
import { signOut } from "$/auth";
import type { ShellViewer } from "$/viewer";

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
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Separator } from "@/components/ui/separator";
import { forgetShapes } from "@/components/ui/skeleton";

import { siteLinks } from "./links";
import { MenuSheetRow, MenuSheetSection } from "./menu-sheet";

type AccountSection = {
  label: string;
  items: { label: string; href: string; count?: number }[];
};

/** The account entries of the viewer, which the dropdown and the phone sheet both render. */
function accountSections(viewer: ShellViewer): AccountSection[] {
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

function useSignOut() {
  const signOutNow = React.useContext(SignOutContext);
  if (signOutNow === null) throw new Error("the account controls render inside an AccountProvider");
  return signOutNow;
}

/**
 * Holds the one sign-out form of a shell. The menus that submit it unmount when they close, so
 * the form lives here, outside them, and they call its `submit`. Signing out also clears the
 * skeleton shapes Skullet keeps in localStorage, so the next person on this device doesn't see
 * the outline of this account's pages.
 */
export function AccountProvider({ children }: { children: React.ReactNode }) {
  const form = useForm(signOut);
  const submit = React.useCallback(() => {
    forgetShapes();
    void form.submit();
  }, [form]);

  return (
    <SignOutContext value={submit}>
      <form {...form.props} hidden>
        {form.hidden}
      </form>
      {children}
    </SignOutContext>
  );
}

export function ViewerAvatar({ viewer }: { viewer: ShellViewer }) {
  return (
    <Avatar>
      {viewer.avatarUrl != null && <AvatarImage src={viewer.avatarUrl} alt="" />}
      <AvatarFallback>{viewer.displayName.slice(0, 1) || viewer.username.slice(0, 1)}</AvatarFallback>
    </Avatar>
  );
}

/** The divider and the avatar menu that end the actions of a header from `md` up. */
export function AccountMenu({ viewer }: { viewer: ShellViewer }) {
  const signOutNow = useSignOut();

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
              aria-label={`Account: ${viewer.displayName || viewer.username}`}
            />
          }
        >
          <ViewerAvatar viewer={viewer} />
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
          <DropdownMenuItem onClick={signOutNow}>Sign out</DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
    </>
  );
}

/** The account part of a phone ☰ sheet. */
export function AccountSheetSections({ viewer }: { viewer: ShellViewer }) {
  const signOutNow = useSignOut();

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
      <MenuSheetRow title="Sign out" onSelect={signOutNow} />
    </>
  );
}
