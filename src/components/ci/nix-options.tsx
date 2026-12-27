"use client";

import * as React from "react";
import { type NixModuleOptions, nixModuleOptions } from "$/nix_options";
import { Badge } from "@/components/ui/badge";
import { Card } from "@/components/ui/card";
import { codeHref, commitRev } from "@/lib/project-route";

/**
 * Searchable explorer for statically discovered NixOS / Home-Manager `mkOption` and
 * `mkEnableOption` declarations across `.nix` modules (zero VM boot).
 */
export function NixModuleOptionsCard({ path, commit }: { path: string; commit: string }) {
  const [{ options, unread, truncated }, setFound] = React.useState<NixModuleOptions>({ options: [], unread: [], truncated: false });
  const [query, setQuery] = React.useState("");

  React.useEffect(() => {
    let active = true;
    nixModuleOptions(path, commit).then(
      (data) => {
        if (active) setFound(data);
      },
      () => {},
    );
    return () => {
      active = false;
    };
  }, [path, commit]);

  const filtered = React.useMemo(() => {
    const needle = query.trim().toLowerCase();
    if (needle === "") return options;
    return options.filter(
      (opt) =>
        opt.path.toLowerCase().includes(needle) ||
        opt.file.toLowerCase().includes(needle) ||
        (opt.description?.toLowerCase().includes(needle) ?? false) ||
        (opt.optionType?.toLowerCase().includes(needle) ?? false),
    );
  }, [options, query]);

  if (options.length === 0 && unread.length === 0 && !truncated) return null;

  return (
    <Card className="min-w-0 gap-2.5 p-3.5">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="text-label font-bold text-foreground">Module options</h2>
        <Badge tone="outline" size="sm">
          {options.length}
          {truncated && "+"}
        </Badge>
      </div>
      {truncated && <p className="text-caption text-muted-foreground">Not all files or options are listed.</p>}
      {options.length > 6 && (
        <input
          type="search"
          value={query}
          onChange={(event) => setQuery(event.target.value)}
          placeholder="Search options (e.g. services., enable, port)…"
          aria-label="Search Nix module options"
          className="h-7 w-full rounded-md border border-input bg-background px-2 text-caption text-foreground placeholder:text-muted-foreground focus-visible:outline-2 focus-visible:outline-ring"
        />
      )}
      {unread.length > 0 && (
        <p className="wrap-anywhere text-caption text-muted-foreground">
          Not searched, because {unread.length === 1 ? "it is" : "they are"} too large or can’t be parsed in time:{" "}
          <span className="font-mono">{unread.slice(0, 5).join(", ")}</span>
          {unread.length > 5 && ` and ${unread.length - 5} more`}.
        </p>
      )}
      {options.length === 0 ? null : filtered.length === 0 ? (
        <p className="text-caption text-muted-foreground">No options match “{query.trim()}”.</p>
      ) : (
        <ul className="max-h-96 divide-y divide-border overflow-auto rounded-md border bg-card-muted">
          {filtered.slice(0, 100).map((opt) => (
            <li key={`${opt.file}:${opt.line}:${opt.path}`} className="flex flex-col gap-1 px-3 py-2 text-caption">
              <div className="flex flex-wrap items-baseline gap-2">
                <span className="font-mono font-bold text-foreground">{opt.path}</span>
                {opt.optionType && (
                  <Badge tone="outline" size="sm" className="font-mono">
                    {opt.optionType}
                  </Badge>
                )}
                <div className="flex-1" />
                <a
                  href={`${codeHref(path, commitRev(commit), opt.file)}#L${opt.line}`}
                  className="shrink-0 font-mono text-[11px] text-accent hover:underline"
                >
                  {opt.file}:{opt.line}
                </a>
              </div>
              {opt.description && <p className="text-foreground">{opt.description}</p>}
              {(opt.defaultValue !== null || opt.example !== null) && (
                <div className="flex flex-wrap gap-x-4 gap-y-0.5 font-mono text-[11px] text-muted-foreground">
                  {opt.defaultValue !== null && (
                    <span>
                      default: <code className="text-foreground">{opt.defaultValue}</code>
                    </span>
                  )}
                  {opt.example !== null && (
                    <span>
                      example: <code className="text-foreground">{opt.example}</code>
                    </span>
                  )}
                </div>
              )}
            </li>
          ))}
        </ul>
      )}
      {filtered.length > 100 && (
        <p className="text-caption text-muted-foreground">
          Showing 100 of {filtered.length} matching options; refine the search to see more.
        </p>
      )}
    </Card>
  );
}
