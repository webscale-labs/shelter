import type * as React from "react";
import ArrowLeft02Icon from "@hugeicons/core-free-icons/ArrowLeft02Icon";
import { HugeiconsIcon } from "@hugeicons/react";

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

/** The back arrow before a project name: home, as tall as the name and its description. */
export function BackLink({ size }: { size: "lg" | "sm" }) {
  return (
    <a
      href={siteLinks.home}
      aria-label="Your projects"
      className={cn(
        "grid shrink-0 place-items-center rounded-sm text-primary hover:text-primary-hover",
        "focus-ring outline-transparent focus-visible:outline-ring",
        "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
        size === "lg" ? "size-13" : "size-9",
      )}
    >
      <HugeiconsIcon
        icon={ArrowLeft02Icon}
        strokeWidth={2.5}
        className={size === "lg" ? "size-9.75" : "size-6.75"}
      />
    </a>
  );
}

/** The name and tagline of a header, linking to `href`. */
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
