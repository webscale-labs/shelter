"use client";

import * as React from "react";
import { useRequest } from "$routes";

import { Button } from "@/components/ui/button";
import { ViewerContext } from "@/components/wiki/drafts";

import { signInHref } from "./links";

/** Whether the page is shown to a visitor without an account, who can only read, or waits for the page of its user (`own-page.ts`). */
export function useVisiting(): boolean {
  return React.useContext(ViewerContext) === null;
}

/**
 * What needs an account, which a visitor doesn't see. A visitor gets `otherwise` in its place. A
 * browser that is signed in shows `children` at once, before the page knows whose it is, so they
 * have to be the same for every user.
 */
export function WithAccount({ children, otherwise }: { children: React.ReactNode; otherwise?: React.ReactNode }) {
  const visiting = useVisiting();
  // `children` stay at their place when the page of the user loads, so what was typed in them stays.
  return (
    <>
      <div className={visiting ? "hidden account:contents" : "contents"}>{children}</div>
      {visiting && otherwise !== undefined && <div className="contents account:hidden">{otherwise}</div>}
    </>
  );
}

/** Whether this browser is signed in, also while the page waits for the one of its user. Ask in an event handler. */
export function hasAccount(): boolean {
  return document.documentElement.dataset.account !== undefined;
}

/** The sign-in page, which leads back to this page. */
export function useSignInHref(): string {
  const { pathname, searchParams } = useRequest();
  return signInHref(pathname, searchParams);
}

/** What a visitor gets in place of a form: a card that says what an account is for. */
export function SignInCard({ children }: { children: React.ReactNode }) {
  return (
    <div className="flex flex-wrap items-center justify-between gap-3 rounded-md border border-border bg-card p-4">
      <p className="text-label text-muted-foreground">{children}</p>
      <Button variant="secondary" render={<a href={useSignInHref()} />}>Sign in</Button>
    </div>
  );
}
