"use client";

import * as React from "react";
import { useRequest } from "$routes";

import { Button } from "@/components/ui/button";
import { ViewerContext } from "@/components/wiki/drafts";

import { signInHref } from "./links";

/** Whether the page is shown to a visitor without an account, who can only read. */
export function useVisiting(): boolean {
  return React.useContext(ViewerContext) === null;
}

/** What needs an account, which a visitor doesn't see. A visitor gets `otherwise` in its place. */
export function WithAccount({ children, otherwise = null }: { children: React.ReactNode; otherwise?: React.ReactNode }) {
  return useVisiting() ? otherwise : children;
}

/** The sign-in page, which leads back to this page. */
export function useSignInHref(): string {
  const { pathname, searchParams } = useRequest();
  return signInHref(pathname, searchParams);
}

/** What a visitor gets in place of a form: a card that says what an account is for. */
export function SignInCard({ children, id }: { children: React.ReactNode; id?: string }) {
  return (
    <div id={id} className="flex scroll-mt-24 flex-wrap items-center justify-between gap-3 rounded-md border border-border bg-card p-4">
      <p className="text-label text-muted-foreground">{children}</p>
      <Button variant="secondary" render={<a href={useSignInHref()} />}>Sign in</Button>
    </div>
  );
}
