import { siteLinks } from "@/components/shell/links";

import type { RootErrorProps } from "./$types";

import "./layout.css";

/**
 * The page of a render that failed with no `error.tsx` above the failure, or in the root layout.
 * Treat renders it without layouts, in a minimal document, so it needs no shell or providers. The
 * digest is the one the server's log record of the failure holds.
 */
export default function RootError({ error }: RootErrorProps) {
  return (
    <main className="flex min-h-dvh flex-col items-center justify-center gap-3 bg-background px-4 text-center text-foreground">
      <p className="font-display text-title text-muted-foreground">{error.status}</p>
      <h1 className="font-display text-lead">Something went wrong</h1>
      <p className="max-w-130 text-label text-balance text-muted-foreground">{error.message}</p>
      {error.digest && (
        <p className="font-mono text-caption text-muted-foreground">
          Error <span className="select-all">{error.digest}</span>
        </p>
      )}
      <a href={siteLinks.home} className="pt-2 text-label font-bold text-accent hover:text-accent-hover">
        Go to your projects
      </a>
    </main>
  );
}
