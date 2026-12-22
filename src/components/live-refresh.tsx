"use client";

import * as React from "react";
import { refresh, TreatServerError } from "@treatjs/client";
import { type Reactive, useReactive } from "@treatjs/reactive";

/**
 * Renders the page again each time the live stamp of its project changes, and once the project is
 * gone for the viewer (deleted, moved, or private by now), which shows the not-found page. A page
 * that has something to lose passes `onGone`, which runs in place of the last refresh.
 */
export function LiveRefresh({ seed, onGone }: { seed: Reactive<number>; onGone?: () => void }) {
  const { data, error } = useReactive(seed);
  const gone = error instanceof TreatServerError && error.status === 404;
  const seen = React.useRef(data);
  const running = React.useRef(false);
  const again = React.useRef(false);
  React.useEffect(() => {
    if (data === undefined || data === seen.current) return;
    seen.current = data;
    if (running.current) {
      again.current = true;
      return;
    }
    running.current = true;
    void (async () => {
      do {
        again.current = false;
        await refresh().catch(() => {});
      } while (again.current);
      running.current = false;
    })();
  }, [data]);
  React.useEffect(() => {
    if (!gone) return;
    if (onGone) onGone();
    else void refresh().catch(() => {});
  }, [gone]);
  return null;
}
