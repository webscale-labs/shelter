"use client";

import * as React from "react";
import { closureSnapshot } from "$/ci_automation";
import type { ClosureSnapshotView } from "$/nix_diff";
import { useOrigin } from "@/components/shell/clone";
import { errorMessage } from "@/components/problem";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { formatSize, plural } from "@/lib/format";
import { projectCacheHref } from "@/lib/project-route";

/**
 * Interactive runtime closure breakdown for a cached Nix package output: proportional size bars,
 * live dependency search ("why is X in my closure?"), and a one-click `nix copy` command.
 */
export function ClosureExplorer({
  path,
  commit,
  attr,
  system,
  storePath,
  onClose,
}: {
  path: string;
  commit: string;
  attr: string;
  system: string;
  storePath?: string | null;
  onClose?: () => void;
}) {
  const origin = useOrigin();
  const [snapshot, setSnapshot] = React.useState<ClosureSnapshotView | null>(null);
  const [loading, setLoading] = React.useState(true);
  const [error, setError] = React.useState<string | null>(null);
  const [query, setQuery] = React.useState("");
  const [copied, setCopied] = React.useState(false);

  React.useEffect(() => {
    let active = true;
    setLoading(true);
    setError(null);
    closureSnapshot(path, commit, attr, system).then(
      (result) => {
        if (!active) return;
        setSnapshot(result);
        setLoading(false);
      },
      (err: unknown) => {
        if (!active) return;
        setError(errorMessage(err));
        setLoading(false);
      },
    );
    return () => {
      active = false;
    };
  }, [path, commit, attr, system]);

  const effectiveStorePath = snapshot?.root ?? storePath ?? null;
  const copyCmd =
    origin && effectiveStorePath
      ? `nix copy --from ${origin}${projectCacheHref(path)} ${effectiveStorePath}`
      : null;

  const filtered = React.useMemo(() => {
    if (!snapshot) return [];
    const needle = query.trim().toLowerCase();
    if (needle === "") return snapshot.entries;
    return snapshot.entries.filter(
      (entry) =>
        entry.name.toLowerCase().includes(needle) ||
        (entry.version?.toLowerCase().includes(needle) ?? false) ||
        entry.path.toLowerCase().includes(needle),
    );
  }, [snapshot, query]);

  const maxSize = snapshot?.entries[0]?.narSize ?? 1;

  return (
    <div className="flex min-w-0 flex-col gap-2 rounded-md border bg-card-muted p-3 text-caption">
      <div className="flex min-w-0 flex-wrap items-center gap-2">
        <span className="font-mono font-bold text-foreground">
          packages.{system}.{attr}
        </span>
        {snapshot && (
          <Badge tone="outline" size="sm">
            {formatSize(snapshot.totalSize)} · {snapshot.pathCount} {plural(snapshot.pathCount, "path")}
          </Badge>
        )}
        <div className="flex-1" />
        {copyCmd && (
          <Button
            type="button"
            size="sm"
            variant="secondary"
            onClick={() => {
              void navigator.clipboard.writeText(copyCmd).then(() => {
                setCopied(true);
                window.setTimeout(() => setCopied(false), 1800);
              });
            }}
          >
            {copied ? "Copied nix copy" : "Copy nix copy"}
          </Button>
        )}
        {onClose && (
          <Button type="button" size="sm" variant="ghost" onClick={onClose}>
            Close
          </Button>
        )}
      </div>

      {effectiveStorePath && (
        <code className="truncate font-mono text-[11px]/[16px] text-muted-foreground" title={effectiveStorePath}>
          {effectiveStorePath}
        </code>
      )}

      {loading && <p className="text-muted-foreground">Loading runtime closure…</p>}
      {error && <p className="text-destructive">Could not load closure: {error}</p>}
      {!loading && !error && !snapshot && (
        <p className="text-muted-foreground">No runtime closure snapshot was recorded for this build.</p>
      )}

      {snapshot && (
        <>
          <input
            type="search"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder="Filter closure paths (e.g. python, openssl, gcc)…"
            aria-label="Filter runtime closure paths"
            className="h-7 w-full rounded-md border border-input bg-background px-2 text-caption text-foreground placeholder:text-muted-foreground focus-visible:outline-2 focus-visible:outline-ring"
          />
          {filtered.length === 0 ? (
            <p className="text-muted-foreground">No store paths match “{query.trim()}”.</p>
          ) : (
            <ul className="max-h-72 divide-y divide-border overflow-auto rounded-md border bg-card">
              {filtered.slice(0, 120).map((entry) => {
                const pct =
                  snapshot.totalSize > 0 ? Math.round((entry.narSize / snapshot.totalSize) * 1000) / 10 : 0;
                const barWidth = Math.max(2, Math.round((entry.narSize / Math.max(maxSize, 1)) * 100));
                return (
                  <li key={entry.path} className="flex flex-col gap-1 px-2.5 py-1.5" title={entry.path}>
                    <div className="flex min-w-0 items-baseline gap-2">
                      <span className="truncate font-mono font-semibold text-foreground">{entry.name}</span>
                      {entry.version && (
                        <span className="shrink-0 font-mono text-muted-foreground">{entry.version}</span>
                      )}
                      <div className="flex-1" />
                      <span className="shrink-0 font-mono tabular-nums text-foreground">
                        {formatSize(entry.narSize)}
                      </span>
                      <span className="w-11 shrink-0 text-end font-mono tabular-nums text-muted-foreground">
                        {pct}%
                      </span>
                    </div>
                    <div className="h-1 w-full overflow-hidden rounded-full bg-secondary">
                      <div className="h-full rounded-full bg-accent/70" style={{ width: `${barWidth}%` }} />
                    </div>
                  </li>
                );
              })}
            </ul>
          )}
          {filtered.length > 120 && (
            <p className="text-muted-foreground">
              Showing top 120 of {filtered.length} matching paths; refine the filter to inspect others.
            </p>
          )}
        </>
      )}
    </div>
  );
}
