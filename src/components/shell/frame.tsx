import type * as React from "react";

import { cn } from "@/lib/utils";

import { siteLinks } from "./links";

/** The space between the header and each top-level block of a page: 14, 18, then 20px. */
export const shellGap = "gap-3.5 md:gap-4.5 xl:gap-5";

/**
 * The page frame of every shell: the header, then the page in `<main>`. The padding grows with
 * the window (16px on phones, 24px from `md`, 32px from `xl`); the content stays fluid.
 */
export function ShellFrame({ header, children }: { header: React.ReactNode; children: React.ReactNode }) {
  return (
    <div
      className={cn(
        "flex min-h-dvh flex-col bg-background text-foreground",
        "px-4 pt-4 pb-6 md:px-6 md:pt-6 md:pb-8 xl:px-8 xl:pt-7 xl:pb-10",
        // A page with a pinned bottom bar keeps its last block clear of the bar.
        "max-md:has-data-[slot=bottom-bar]:pb-24",
        shellGap,
      )}
    >
      {header}
      <main className={cn("flex flex-1 flex-col", shellGap)}>{children}</main>
    </div>
  );
}

/**
 * The action bar that phones pin to the bottom of a page, for the actions that wider windows show
 * in a sidebar. It is hidden from `md` up, so the page renders those actions there too.
 */
export function BottomBar({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="bottom-bar"
      className={cn(
        "fixed inset-x-0 bottom-0 z-40 flex items-center gap-2 border-t bg-card px-4 pt-3 md:hidden",
        "pb-[max(--spacing(3),env(safe-area-inset-bottom))]",
        className,
      )}
      {...props}
    />
  );
}

/**
 * The kennel mark before a project name, linking home (Your projects). Its squares stand a little
 * shorter than the name's cap height to the tagline's baseline, and its stroke stays as thick as the
 * name's stems at either size. On hover the house in the top-left cell steps out to the left.
 *
 * The row centers it on the name's cap height to the tagline's baseline, but a lowercase name
 * carries its weight between its x-height and baseline. So it sits half the gap between the cap
 * height and the x-height of Roboto Slab lower: 3px beside the 32px name, 2px beside the 18px one.
 */
export function HomeLink({ size }: { size: "lg" | "sm" }) {
  return (
    <a
      href={siteLinks.home}
      aria-label="Your projects"
      className={cn(
        "group relative shrink-0 rounded-sm text-primary hover:text-primary-hover",
        "focus-ring outline-transparent focus-visible:outline-ring",
        "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
        size === "lg" ? "top-0.75" : "top-0.5",
      )}
    >
      <svg
        viewBox="0 0 39 39"
        fill="none"
        stroke="currentColor"
        strokeWidth={size === "lg" ? 3 : 2.5}
        strokeLinecap="round"
        strokeLinejoin="round"
        aria-hidden="true"
        className={cn("block overflow-visible", size === "lg" ? "size-14.5" : "size-9.5")}
      >
        <path
          vectorEffect="non-scaling-stroke"
          d="M10.9688 17.0621V13.9746M4.875 10.7248L10.2375 4.07854C10.725 3.47187 11.2125 3.47187 11.7 4.07854L17.0625 10.7248V14.6248C17.0625 15.9248 15.925 17.0623 14.625 17.0623H7.3125C6.0125 17.0623 4.875 15.9248 4.875 14.6248V10.7248Z"
          className="motion-safe:transition-transform motion-safe:duration-fast motion-safe:ease-out motion-safe:group-hover:-translate-x-[2.5px] motion-safe:group-hover:duration-base"
        />
        <path
          vectorEffect="non-scaling-stroke"
          d="M25.5125 4.875H30.55C32.5244 4.875 34.125 6.47558 34.125 8.45V13.4875C34.125 15.4619 32.5244 17.0625 30.55 17.0625H25.5125C23.5381 17.0625 21.9375 15.4619 21.9375 13.4875V8.45C21.9375 6.47558 23.5381 4.875 25.5125 4.875ZM8.45 21.9375H13.4875C15.4619 21.9375 17.0625 23.5381 17.0625 25.5125V30.55C17.0625 32.5244 15.4619 34.125 13.4875 34.125H8.45C6.47558 34.125 4.875 32.5244 4.875 30.55V25.5125C4.875 23.5381 6.47558 21.9375 8.45 21.9375ZM25.5125 21.9375H30.55C32.5244 21.9375 34.125 23.5381 34.125 25.5125V30.55C34.125 32.5244 32.5244 34.125 30.55 34.125H25.5125C23.5381 34.125 21.9375 32.5244 21.9375 30.55V25.5125C21.9375 23.5381 23.5381 21.9375 25.5125 21.9375Z"
        />
      </svg>
    </a>
  );
}

/**
 * The name and tagline of a header, linking to `href`. Their line boxes leave more room above the
 * name's capitals than below the last baseline, so a negative top margin of the difference centers
 * the text itself, not its line boxes, on whatever a header row centers beside it. The offsets
 * follow from the Roboto Slab and Inika metrics at these sizes.
 */
export function Identity({
  href,
  name,
  tagline,
  size,
}: {
  href: string;
  name: string;
  tagline: string;
  size: "lg" | "sm";
}) {
  return (
    <a
      href={href}
      className={cn(
        "flex min-w-0 flex-col rounded-sm focus-ring outline-transparent focus-visible:outline-ring",
        size === "lg" ? "gap-0.75" : "gap-px",
        size === "lg" ? (tagline !== "" ? "-mt-[9.75px]" : "-mt-[2.25px]") : tagline !== "" ? "-mt-[2.25px]" : "-mt-[1.25px]",
      )}
    >
      <span
        className={cn(
          "truncate font-display text-foreground",
          size === "lg" ? "text-tagline font-light tracking-[-0.025em]" : "text-tab",
        )}
      >
        {name}
      </span>
      {tagline !== "" && <span className="truncate text-caption text-muted-foreground">{tagline}</span>}
    </a>
  );
}
