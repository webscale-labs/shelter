import type { ComponentProps } from "react";
import { MiddleTruncate } from "@/components/ui/middle-truncate";
import { cn } from "@/lib/utils";

/** Longest name that isn't measured: it fits a phone. */
const SHORT = 24;

/**
 * The name of a file or directory on one line. A long one gives up its middle where it doesn't fit,
 * so its start and its extension still show, and has the full name as its tooltip. A directory can
 * list thousands of names, so the short ones are plain text.
 */
export function FileName({ className, children, ...props }: Omit<ComponentProps<"span">, "children"> & { children: string }) {
  if (children.length <= SHORT) {
    return <span className={cn("min-w-0 truncate", className)} {...props}>{children}</span>;
  }
  return <MiddleTruncate keepEnd={12} className={className} {...props}>{children}</MiddleTruncate>;
}
