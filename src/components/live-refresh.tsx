"use client";

import * as React from "react";
import { refresh } from "@treatjs/client";
import { type Reactive, useReactive } from "@treatjs/reactive";

/** Renders the page again each time the live stamp of its project changes. */
export function LiveRefresh({ seed }: { seed: Reactive<number> }) {
  const { data } = useReactive(seed);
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
  return null;
}
