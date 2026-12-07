"use client";

import { CopyButton } from "@/components/ui/copy-button";

/**
 * Copies the whole file behind the raw link `href`, read when clicked: the page's text may be
 * truncated, and passing it again as a prop would send it to the browser twice.
 */
export function CopyRawButton({ href, "aria-label": ariaLabel }: { href: string; "aria-label": string }) {
  return (
    <CopyButton
      value={async () => {
        const response = await fetch(href);
        if (!response.ok) throw new Error(`${response.status} ${response.statusText}`);
        return response.text();
      }}
      aria-label={ariaLabel}
      className="text-muted-foreground"
    />
  );
}
