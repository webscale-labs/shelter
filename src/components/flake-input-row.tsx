import type { ReactNode } from "react";

import { Time } from "@/components/time";
import { shortId } from "@/lib/format";
import { unixDate } from "@/lib/time";

/** `children` as a link to `href`, which can be another site, or as they are without one. */
export function UpstreamLink({ href, className = "hover:text-foreground hover:underline", children }: {
  href: string | null;
  className?: string;
  children: ReactNode;
}) {
  if (href === null) return children;
  const external = !href.startsWith("/");
  return (
    <a href={href} target={external ? "_blank" : undefined} rel={external ? "noreferrer" : undefined} className={className}>
      {children}
    </a>
  );
}

/** An input of a flake or a Tack pinset: its name with `badges`, its source, its locked commit, and that commit's age. */
export function InputRow({ name, badges, source, rev, repoUrl, revUrl, lastModified }: {
  name: string;
  badges: ReactNode;
  source: string;
  rev: string | null;
  repoUrl: string | null;
  revUrl: string | null;
  /** In seconds since the Unix epoch. */
  lastModified: number | null;
}) {
  const date = unixDate(lastModified);
  return (
    <div className="flex min-w-0 items-center gap-1.5">
      <div className="flex min-w-0 flex-col gap-px text-caption leading-4">
        <span className="flex flex-wrap items-center gap-1 font-mono font-bold text-foreground">
          <UpstreamLink href={repoUrl} className="hover:underline">{name}</UpstreamLink>
          {badges}
        </span>
        <span className="truncate font-mono text-muted-foreground" title={source}>
          <UpstreamLink href={repoUrl}>{source}</UpstreamLink>
          {rev && (
            <>
              {" @ "}
              <UpstreamLink href={revUrl}>{shortId(rev)}</UpstreamLink>
            </>
          )}
        </span>
      </div>
      <div className="flex-1" />
      {date && (
        <span className="shrink-0 text-caption text-muted-foreground">
          <Time value={date.toISOString()} />
        </span>
      )}
    </div>
  );
}
