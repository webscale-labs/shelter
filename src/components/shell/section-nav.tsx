"use client";

import * as React from "react";
import { flushSync } from "react-dom";
import { navigate } from "@treatjs/client";

import { AnimatedNumber } from "@/components/ui/animated-number";
import {
  tabsCountVariants,
  tabsIndicatorVariants,
  tabsListVariants,
  tabsTriggerVariants,
} from "@/components/ui/tabs";
import { cn } from "@/lib/utils";

import type { NavItem } from "./types";

type Box = { left: number; top: number; width: number; height: number };

/** A link of the nav; its label may hold markup, such as lining figures. */
type SectionNavItem = Omit<NavItem, "label"> & { label: React.ReactNode };

/**
 * The segmented section links of a header: a `<nav>` of plain links, so each one is in the tab
 * order and `aria-current` marks the page that has loaded.
 *
 * The pill slides like the segmented Tabs indicator. A click moves it at once and starts client
 * navigation. When the navigation commits, `active` takes over; when something else cancels it,
 * such as the back button or the palette, the pill slides back. Only the latest click's
 * navigation clears the pick: a second click cancels the first navigation, and that cancel must
 * not pull the pill back to the old page while the second one loads. A repeated click on the
 * pending link starts nothing, so the request in flight is not restarted. The pending pick is
 * plain state, not `useOptimistic`: an action transition held open until the commit would
 * entangle with the transition that commits the new page, and
 * neither would finish. The nav must stay mounted across the pages it links, so it lives in a
 * layout. Until the first measurement the active link draws its own pill, so the server output
 * already shows it.
 */
export function SectionNav({
  label,
  items,
  active,
  size,
  scroll = false,
  plainCounts = false,
  className,
  listClassName,
  linkClassName,
}: {
  label: string;
  items: readonly SectionNavItem[];
  /** The `id` of the item of the loaded page, or `null` when the page is none of them. */
  active: string | null;
  size: "lg" | "xl";
  /**
   * A full-width strip. Its links share it in equal parts while they fit; a link whose label
   * needs more keeps its width, and once the labels overflow, the strip scrolls sideways.
   */
  scroll?: boolean;
  /** Counts as plain caption text instead of a pill. */
  plainCounts?: boolean;
  className?: string;
  /** Classes of the pill track, such as `w-full` for a nav on a row of its own. */
  listClassName?: string;
  linkClassName?: string;
}) {
  // The link picked while its page loads, valid only while `active` is still the page it left.
  const [pending, setPending] = React.useState<{ from: string | null; id: string } | null>(null);
  const shown = pending !== null && pending.from === active ? pending.id : active;
  const listRef = React.useRef<HTMLDivElement>(null);
  const [box, setBox] = React.useState<(Box & { resizeKey: number }) | null>(null);
  const scrolledOnce = React.useRef(false);

  React.useLayoutEffect(() => {
    const list = listRef.current;
    const link = shown === null ? null : findLink(list, shown);
    if (list === null || link === null) {
      setBox(null);
      return;
    }

    let measured: Box | undefined;
    const measure = (resized: boolean) => {
      // The header of another breakpoint is under `display: none` and has no box.
      if (list.offsetParent === null) return;
      const listRect = list.getBoundingClientRect();
      const linkRect = link.getBoundingClientRect();
      const next = {
        left: linkRect.left - listRect.left - list.clientLeft + list.scrollLeft,
        top: linkRect.top - listRect.top - list.clientTop + list.scrollTop,
        width: linkRect.width,
        height: linkRect.height,
      };
      if (
        measured?.left === next.left &&
        measured.top === next.top &&
        measured.width === next.width &&
        measured.height === next.height
      ) {
        return;
      }
      measured = next;

      const update = () =>
        setBox((previous) => ({
          ...next,
          resizeKey: (previous?.resizeKey ?? 0) + (resized ? 1 : 0),
        }));
      // Start a fresh pill at the resized bounds before paint. Tab changes reuse the
      // existing pill and its slide; the observer's initial notification is a no-op.
      if (resized) flushSync(update);
      else update();
    };
    measure(false);
    const observer = new ResizeObserver(() => measure(true));
    observer.observe(list);
    observer.observe(link);
    return () => observer.disconnect();
  }, [shown, items]);

  // Keep the current link of the strip in view, scrolling only the strip itself.
  React.useEffect(() => {
    const list = listRef.current;
    const link = shown === null ? null : findLink(list, shown);
    if (!scroll || list === null || link === null || list.offsetParent === null) return;

    const start = link.offsetLeft;
    const end = start + link.offsetWidth;
    const inset = parseFloat(getComputedStyle(list).paddingInlineStart) || 0;
    let left = list.scrollLeft;
    if (start - inset < left) left = start - inset;
    else if (end + inset > left + list.clientWidth) left = end + inset - list.clientWidth;

    const reduceMotion = matchMedia("(prefers-reduced-motion: reduce)").matches;
    list.scrollTo({ left, behavior: scrolledOnce.current && !reduceMotion ? "smooth" : "instant" });
    scrolledOnce.current = true;
  }, [scroll, shown]);

  function follow(event: React.MouseEvent<HTMLAnchorElement>, item: SectionNavItem) {
    if (
      event.defaultPrevented ||
      event.button !== 0 ||
      event.metaKey ||
      event.ctrlKey ||
      event.shiftKey ||
      event.altKey ||
      item.id === active
    ) {
      return;
    }
    event.preventDefault();
    if (item.id === shown) return;
    const pick = { from: active, id: item.id };
    setPending(pick);
    void navigate(item.href).then(() => setPending((current) => (current === pick ? null : current)));
  }

  return (
    <nav aria-label={label} className={className}>
      <div
        ref={listRef}
        className={cn(
          tabsListVariants({ variant: "segmented", size }),
          scroll && "w-full overflow-x-auto overscroll-x-contain scroll-fade-x [scrollbar-width:none]",
          listClassName,
        )}
      >
        {items.map((item) => {
          const current = item.id === shown;
          return (
            <a
              key={item.id}
              href={item.href}
              data-section={item.id}
              data-active={current ? "" : undefined}
              aria-current={item.id === active ? "page" : undefined}
              onClick={(event) => follow(event, item)}
              className={cn(
                tabsTriggerVariants({ variant: "segmented", size }),
                "shrink-0 border border-transparent",
                // A basis of 0 splits the strip evenly, and a flex item never shrinks below its
                // content, so overflowing labels keep their widths and the strip scrolls instead.
                scroll && "grow basis-0",
                box === null && current && "border-border bg-background",
                linkClassName,
              )}
            >
              {item.label}
              {item.count !== undefined && (
                <>
                  <span
                    aria-hidden
                    className={tabsCountVariants({ variant: plainCounts ? "line" : "segmented" })}
                  >
                    <AnimatedNumber
                      value={item.count}
                      className={plainCounts ? undefined : "-translate-y-[0.125em]"}
                    />
                  </span>
                  <span className="sr-only">
                    {`, ${item.count}${item.countLabel ? ` ${item.countLabel}` : ""}`}
                  </span>
                </>
              )}
            </a>
          );
        })}
        {box !== null && (
          <span
            key={box.resizeKey}
            aria-hidden
            data-slot="tabs-indicator"
            className={tabsIndicatorVariants({ variant: "segmented" })}
            style={
              {
                "--active-tab-left": `${box.left}px`,
                "--active-tab-top": `${box.top}px`,
                "--active-tab-width": `${box.width}px`,
                "--active-tab-height": `${box.height}px`,
              } as React.CSSProperties
            }
          />
        )}
      </div>
    </nav>
  );
}

function findLink(list: HTMLDivElement | null, id: string): HTMLAnchorElement | null {
  return list?.querySelector<HTMLAnchorElement>(`a[data-section="${CSS.escape(id)}"]`) ?? null;
}
