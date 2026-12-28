"use client";

import { useEffect, useRef, useState, type ReactNode } from "react";
import { cn, isPlainClick, prefersReducedMotion } from "@/lib/utils";

/**
 * One section of a settings panel; `id` is the anchor the settings nav scrolls to. `badge` sits
 * beside the title.
 */
export function SettingsSection({ id, title, badge, description, action, className, children }: {
  id: string;
  title: string;
  badge?: ReactNode;
  description?: ReactNode;
  action?: ReactNode;
  className?: string;
  children: ReactNode;
}) {
  return (
    <section id={id} aria-labelledby={`${id}-title`} className={cn("flex min-w-0 scroll-mt-4 flex-col gap-3.5 p-4 lg:p-[18px]", className)}>
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="min-w-0">
          <div className="flex flex-wrap items-center gap-2">
            <h2 id={`${id}-title`} className="font-semibold">{title}</h2>
            {badge}
          </div>
          {description && <p className="text-caption text-muted-foreground">{description}</p>}
        </div>
        {action}
      </div>
      {children}
    </section>
  );
}

/** Why something in a settings section failed. */
export function SettingsError({ children }: { children: ReactNode }) {
  return (
    <p role="alert" className="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-caption text-destructive">
      {children}
    </p>
  );
}

/** How far below the viewport top a section's top must reach for its link to become current. */
const SPY_OFFSET = 96;

/**
 * The sidebar of a one-page settings panel. Each link names the element `id` that starts its
 * part of the page. On that page (`inPage`) a link smooth-scrolls to it. The picked part, or the
 * one in the URL hash on load, stays current until the reader scrolls on their own: a short page
 * cannot bring a late part to the top, so position alone would mark another one. Otherwise the
 * last part whose top has passed `SPY_OFFSET` is current, or the last part at the page end.
 * Elsewhere each link loads `base` at that part, and `active` is current.
 */
export function SettingsNav({ label, base, sections, inPage = true, active }: {
  label: string;
  base: string;
  sections: readonly (readonly [id: string, label: string])[];
  inPage?: boolean;
  active?: string;
}) {
  const [spied, setSpied] = useState<string>(sections[0][0]);
  const held = useRef(false);
  const current = inPage ? spied : active;

  useEffect(() => {
    if (!inPage) return;
    let frame = 0;
    const update = () => {
      frame = 0;
      if (held.current) return;
      const atEnd = window.innerHeight + window.scrollY >= document.documentElement.scrollHeight - 2;
      let next = sections[0][0];
      for (const [id] of sections) {
        const top = document.getElementById(id)?.getBoundingClientRect().top;
        if (top !== undefined && top <= SPY_OFFSET) next = id;
      }
      setSpied(atEnd ? sections[sections.length - 1][0] : next);
    };
    const schedule = () => { frame ||= requestAnimationFrame(update); };
    const release = () => { held.current = false; };
    const hashed = sections.find(([id]) => `#${id}` === location.hash);
    if (hashed) {
      held.current = true;
      setSpied(hashed[0]);
    } else {
      update();
    }
    const input = ["wheel", "touchmove", "keydown", "pointerdown"] as const;
    for (const type of input) window.addEventListener(type, release, { passive: true });
    window.addEventListener("scroll", schedule, { passive: true });
    window.addEventListener("resize", schedule);
    return () => {
      cancelAnimationFrame(frame);
      for (const type of input) window.removeEventListener(type, release);
      window.removeEventListener("scroll", schedule);
      window.removeEventListener("resize", schedule);
    };
  }, [inPage, sections]);

  return (
    <nav aria-label={label} className="flex min-w-0 gap-0.5 overflow-x-auto rounded-md border bg-secondary p-0.5 md:sticky md:top-4 md:flex-col md:bg-card md:p-2">
      {sections.map(([id, text]) => (
        <a key={id} href={`${base}#${id}`} aria-current={current === id ? "location" : undefined}
          onClick={inPage ? (event) => {
            const section = document.getElementById(id);
            if (!section || !isPlainClick(event)) return;
            event.preventDefault();
            // The click's own pointerdown has released the hold already; hold for this pick.
            held.current = true;
            setSpied(id);
            history.replaceState(history.state, "", `#${id}`);
            const smooth = !prefersReducedMotion();
            section.scrollIntoView({ behavior: smooth ? "smooth" : "instant", block: "start" });
          } : undefined}
          className={cn("whitespace-nowrap rounded-sm px-2 py-1 text-caption focus-ring md:px-2.5 md:py-2 md:text-label",
            current === id ? "bg-background text-foreground md:bg-secondary md:font-semibold" : "text-muted-foreground hover:bg-background/60 md:text-foreground md:hover:bg-secondary/60")}>
          {text}
        </a>
      ))}
    </nav>
  );
}
