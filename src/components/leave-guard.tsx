"use client";

import * as React from "react";
import { navigate } from "@treatjs/client";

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
import { installLeaveGuard } from "@/lib/leave-guard";

/**
 * Asks before the reader leaves the page while `when` holds: with a dialog that says `children` for a
 * link, for Back and Forward, and for `leavePage`, and with the browser's own one for a reload and a
 * closed tab. `onLeave` runs once the reader has agreed to the dialog. A reader who stays gets the
 * focus back where it was, or on `home()` if that is gone, as with the command palette.
 */
export function LeaveGuard({ when, title, onLeave, home, children }: {
  when: boolean;
  title: string;
  onLeave?: () => void;
  home: () => HTMLElement | null;
  children: React.ReactNode;
}) {
  const [leave, setLeave] = React.useState<(() => void) | null>(null);
  const asked = React.useRef<Element | null>(null);
  const left = React.useRef(false);

  React.useEffect(() => {
    if (!when) return;
    left.current = false;
    const ask = (next: () => void) => {
      asked.current = document.activeElement;
      setLeave(() => next);
    };
    const uninstall = installLeaveGuard(ask);

    const onUnload = (event: BeforeUnloadEvent) => {
      if (!left.current) event.preventDefault();
    };

    // A click that something else handled, or that opens another tab, leaves nothing.
    const onClick = (event: MouseEvent) => {
      if (left.current || event.defaultPrevented || event.button !== 0) return;
      if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
      const link = event.target instanceof Element ? event.target.closest<HTMLAnchorElement>("a[href]") : null;
      if (link === null || link.hasAttribute("download") || !["", "_self"].includes(link.target)) return;
      const url = new URL(link.href, location.href);
      if (!/^https?:$/.test(url.protocol) || (url.hash !== "" && samePage(url))) return;
      event.preventDefault();
      ask(() => {
        if (url.origin === location.origin) void navigate(url.href);
        else location.assign(url);
      });
    };

    // The browser has moved already when it tells. So the page goes back to its own entry, before
    // the runtime sees the move, and repeats the move once the reader agrees.
    const home = entryIndex();
    let returning = false;
    const onPopState = (event: PopStateEvent) => {
      if (left.current) return;
      if (returning) {
        returning = false;
        event.stopImmediatePropagation();
        return;
      }
      if (samePage(new URL(location.href), page)) return;
      event.stopImmediatePropagation();
      const now = entryIndex();
      const steps = home === null || now === null ? -1 : now - home;
      returning = true;
      history.go(-steps);
      ask(() => history.go(steps));
    };
    const page = new URL(location.href);

    window.addEventListener("beforeunload", onUnload);
    window.addEventListener("click", onClick, true);
    window.addEventListener("popstate", onPopState, true);
    return () => {
      uninstall();
      window.removeEventListener("beforeunload", onUnload);
      window.removeEventListener("click", onClick, true);
      window.removeEventListener("popstate", onPopState, true);
    };
  }, [when]);

  return (
    <AlertDialog open={leave !== null} onOpenChange={(open) => { if (!open) setLeave(null); }}>
      <AlertDialogContent
        finalFocus={() => {
          const from = asked.current;
          const there = from instanceof HTMLElement && from !== document.body && from.isConnected && from.closest("[role=dialog]") === null;
          return there ? from : (home() ?? true);
        }}
      >
        <AlertDialogHeader>
          <AlertDialogTitle>{title}</AlertDialogTitle>
          <AlertDialogDescription>{children}</AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel>Keep editing</AlertDialogCancel>
          <AlertDialogAction
            onClick={() => {
              left.current = true;
              onLeave?.();
              setLeave(null);
              leave?.();
            }}
          >
            Leave
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}

function samePage(url: URL, page: URL = new URL(location.href)): boolean {
  return url.origin === page.origin && url.pathname === page.pathname && url.search === page.search;
}

/** The place of the current entry in the session history, where the browser tells it. */
function entryIndex(): number | null {
  const { navigation } = window as { navigation?: { currentEntry: { index: number } | null } };
  return navigation?.currentEntry?.index ?? null;
}
