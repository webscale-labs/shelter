import type { ReactNode } from "react";
import { cn } from "@/lib/utils";

/** A bold accent link that leads on, such as "What’s new →". */
export const ACCENT_LINK = "font-bold text-accent hover:text-accent-hover";

/** A quiet link above a page's heading, back to the list it belongs to: "← Releases". */
export function BackLink({ href, className, children }: { href: string; className?: string; children: ReactNode }) {
  return (
    <a href={href} className={cn("w-fit rounded-sm text-caption font-bold text-muted-foreground focus-ring hover:text-foreground", className)}>
      {children}
    </a>
  );
}
