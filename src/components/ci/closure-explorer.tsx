"use client";

import * as React from "react";
import { closureSnapshot } from "$/ci_automation";
import type { ClosureSnapshotView } from "$/nix_diff";
import { useOrigin } from "@/components/shell/clone";
import { errorMessage } from "@/components/problem";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { shellWord } from "@/lib/commands";
import { closureAttr } from "@/lib/flake";
import { formatSize, plural } from "@/lib/format";
import { projectCacheHref } from "@/lib/project-route";

function shortStoreLabel(storePath: string): string {
  const prefix = "/nix/store/";
  if (storePath.startsWith(prefix) && storePath.length > prefix.length + 33) {
    return storePath.slice(prefix.length + 33);
  }
  return storePath;
}

/**
 * Interactive runtime closure breakdown for a cached Nix package output: proportional size bars,
 * live dependency search ("why is X in my closure?"), clickable `nix why-depends` reference
 * chains, and a one-click `nix copy` command. It loads the closure of one output, which needs an
 * account, when it mounts: give it another `key` for another output.
 */
export function ClosureExplorer({
  path,
  commit,
  kind = "packages",
  attr,
  system,
  storePath,
  onClose,
}: {
  path: string;
  commit: string;
  /** The flake output kind of `attr`. */
  kind?: string;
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
  const [copied, setCopied] = React.useState<string | null>(null);
  const [selectedPath, setSelectedPath] = React.useState<string | null>(null);

  React.useEffect(() => {
    let active = true;
    setLoading(true);
    setError(null);
    closureSnapshot(path, commit, closureAttr(kind, attr), system).then(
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
      ? `nix copy --from ${shellWord(`${origin}${projectCacheHref(path)}`)} ${shellWord(effectiveStorePath)}`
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
          {kind}.{system}.{attr}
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
                setCopied("copy");
                window.setTimeout(() => setCopied(null), 1800);
              });
            }}
          >
            {copied === "copy" ? "Copied nix copy" : "Copy nix copy"}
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
            <ul className="max-h-80 divide-y divide-border overflow-auto rounded-md border bg-card">
              {filtered.slice(0, 120).map((entry) => {
                const pct =
                  snapshot.totalSize > 0 ? Math.round((entry.narSize / snapshot.totalSize) * 1000) / 10 : 0;
                const barWidth = Math.max(2, Math.round((entry.narSize / Math.max(maxSize, 1)) * 100));
                const expanded = selectedPath === entry.path;
                const hasWhy = entry.whyPath.length > 1;
                const whyCmd = `nix why-depends ${shellWord(snapshot.root)} ${shellWord(entry.path)}`;
                return (
                  <li key={entry.path} className="flex flex-col gap-1 px-2.5 py-1.5" title={entry.path}>
                    <button
                      type="button"
                      onClick={() => setSelectedPath((cur) => (cur === entry.path ? null : entry.path))}
                      className="flex min-w-0 flex-col gap-1 text-start"
                    >
                      <div className="flex min-w-0 items-baseline gap-2">
                        <span className="truncate font-mono font-semibold text-foreground">{entry.name}</span>
                        {entry.version && (
                          <span className="shrink-0 font-mono text-muted-foreground">{entry.version}</span>
                        )}
                        {entry.referencedBy > 0 && (
                          <span className="shrink-0 text-[11px] text-muted-foreground">
                            · {entry.referencedBy} {plural(entry.referencedBy, "ref")}
                          </span>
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
                    </button>
                    {expanded && (
                      <div className="mt-1 flex flex-col gap-1.5 rounded border border-border bg-card-muted px-2 py-1.5 text-[11px]/[16px]">
                        <code className="truncate font-mono text-muted-foreground" title={entry.path}>
                          {entry.path}
                        </code>
                        {hasWhy ? (
                          <div className="flex flex-wrap items-center gap-1 font-mono">
                            <span className="font-sans font-semibold text-muted-foreground">why-depends:</span>
                            {entry.whyPath.map((hop, index) => (
                              <React.Fragment key={hop}>
                                {index > 0 && <span className="text-muted-foreground">→</span>}
                                <button
                                  type="button"
                                  onClick={() => setQuery(shortStoreLabel(hop))}
                                  className="rounded bg-card px-1 py-0.5 text-foreground hover:underline"
                                  title={`Filter by ${hop}`}
                                >
                                  {shortStoreLabel(hop)}
                                </button>
                              </React.Fragment>
                            ))}
                          </div>
                        ) : (
                          <span className="text-muted-foreground">
                            {entry.path === snapshot.root
                              ? "Root package output."
                              : "Reference graph not recorded for this older snapshot."}
                          </span>
                        )}
                        {entry.path !== snapshot.root && (
                          <button
                            type="button"
                            onClick={() => {
                              void navigator.clipboard.writeText(whyCmd).then(() => {
                                setCopied(entry.path);
                                window.setTimeout(() => setCopied(null), 1600);
                              });
                            }}
                            className="self-start font-mono text-accent hover:underline"
                            title={whyCmd}
                          >
                            {copied === entry.path ? "Copied nix why-depends ✓" : "Copy nix why-depends"}
                          </button>
                        )}
                      </div>
                    )}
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
