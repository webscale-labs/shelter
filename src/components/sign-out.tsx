"use client";

import * as React from "react";

import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { forgetShapes } from "@/components/ui/skeleton";
import { forgetAccount } from "@/components/shell/account-store";
import { forgetDrafts, stillSignedIn, unsavedText } from "@/lib/drafts";

/**
 * Signs this browser out with `submit`, which sends the form for it. Everything that the browser
 * keeps of the account's pages goes first: the outlines of skeletons, and unsaved text, about which
 * the dialog `question` asks. `opener` finds what gets the focus when the user stays, if the button
 * that signs out is in a menu, which has closed by then.
 */
export function useSignOut(submit: () => Promise<{ readonly type: string }>, opener?: () => HTMLElement | null): { signOut: () => void; question: React.ReactNode } {
  const [unsaved, setUnsaved] = React.useState<"here" | "elsewhere" | null>(null);
  const [asking, setAsking] = React.useState(false);

  async function leave() {
    forgetShapes();
    forgetDrafts();
    const outcome = await submit();
    if (outcome.type === "redirect") forgetAccount();
    else stillSignedIn();
  }

  async function signOut() {
    const unsaved = await unsavedText();
    if (unsaved === null) {
      void leave();
      return;
    }
    setUnsaved(unsaved);
    setAsking(true);
  }

  const question = (
    <AlertDialog open={asking} onOpenChange={setAsking}>
      <AlertDialogContent finalFocus={opener && (() => opener() ?? true)}>
        <AlertDialogHeader>
          <AlertDialogTitle>Sign out without saving?</AlertDialogTitle>
          <AlertDialogDescription>
            {unsaved === "elsewhere" ? "Another tab has" : "This tab has"} text that isn’t saved. Signing out deletes it, so that nobody else
            finds it in this browser.
          </AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel>Stay signed in</AlertDialogCancel>
          <AlertDialogAction
            onClick={() => {
              setAsking(false);
              void leave();
            }}
          >
            Sign out
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
  return { signOut: () => void signOut(), question };
}
