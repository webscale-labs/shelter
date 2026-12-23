import { cn } from "@/lib/utils";

/** The outline of something that a page shows once it is the one of its user (`own-page.ts`). Size and round it with classes. */
export function OutlineBar({ className }: { className: string }) {
  return <span aria-hidden className={cn("block animate-pulse bg-muted motion-reduce:animate-none", className)} />;
}
