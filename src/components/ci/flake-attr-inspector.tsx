"use client";

import * as React from "react";
import { type FlakeAttrEvalResult, inspectFlakeAttr } from "$/nix_eval";
import { errorMessage } from "@/components/problem";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";

const SUGGESTED_ATTRS = [
  "packages.x86_64-linux",
  "devShells.x86_64-linux",
  "checks.x86_64-linux",
  "nixosConfigurations",
];

/** The first keys of `result` to look at next, if it is an attribute set and no derivation. */
function drillableKeys(result: FlakeAttrEvalResult): string[] {
  let value: unknown;
  try {
    value = JSON.parse(result.valueJson);
  } catch {
    // A truncated value is no JSON.
    return [];
  }
  if (value === null || typeof value !== "object" || Array.isArray(value)) return [];
  if ("_type" in value && value._type === "derivation") return [];
  return Object.keys(value).filter((key) => !key.startsWith("_")).slice(0, 24);
}

/** Evaluates one attribute of the flake on the server, without a network, and lists its keys to go deeper. */
export function FlakeAttrInspectorCard({
  path,
  rev,
}: {
  path: string;
  rev: string | null;
}) {
  const [attrPath, setAttrPath] = React.useState("");
  const [loading, setLoading] = React.useState(false);
  const [result, setResult] = React.useState<FlakeAttrEvalResult | null>(null);
  const [error, setError] = React.useState<string | null>(null);
  // Only the answer to the latest question shows.
  const latest = React.useRef(0);

  const evaluate = (target: string) => {
    const cleaned = target.trim();
    if (!cleaned) return;
    setAttrPath(cleaned);
    setLoading(true);
    setError(null);
    const request = ++latest.current;
    inspectFlakeAttr(path, rev, cleaned).then(
      (answer) => {
        if (request !== latest.current) return;
        setResult(answer);
        setLoading(false);
      },
      (failure: unknown) => {
        if (request !== latest.current) return;
        setResult(null);
        setError(errorMessage(failure));
        setLoading(false);
      },
    );
  };

  const keys = React.useMemo(() => (result ? drillableKeys(result) : []), [result]);

  return (
    <Card className="min-w-0 gap-2.5 p-3.5">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="text-label font-bold text-foreground">Inspect attribute</h2>
        <span className="text-caption text-muted-foreground">offline · no IFD · 10 s cap</span>
      </div>

      <form
        onSubmit={(event) => {
          event.preventDefault();
          evaluate(attrPath);
        }}
        className="flex flex-wrap items-center gap-2"
      >
        <input
          type="text"
          value={attrPath}
          onChange={(e) => setAttrPath(e.target.value)}
          placeholder="nixosConfigurations.prod.config.services.nginx.virtualHosts"
          className="h-8 min-w-0 flex-1 rounded-md border border-input bg-background px-2.5 font-mono text-caption text-foreground"
        />
        <Button type="submit" size="sm" variant="secondary" disabled={loading || !attrPath.trim()}>
          {loading ? "Evaluating…" : "Evaluate"}
        </Button>
      </form>

      <div className="flex flex-wrap items-center gap-1.5 text-[11px]">
        <span className="text-muted-foreground">Try:</span>
        {SUGGESTED_ATTRS.map((suggestion) => (
          <button
            key={suggestion}
            type="button"
            onClick={() => evaluate(suggestion)}
            className="rounded border border-border bg-card-muted px-1.5 py-0.5 font-mono text-muted-foreground hover:text-foreground"
          >
            {suggestion}
          </button>
        ))}
      </div>

      {error && (
        <p className="rounded-md border border-destructive/40 bg-destructive/10 px-2.5 py-1.5 font-mono text-caption text-destructive">
          {error}
        </p>
      )}

      {result && (
        <div className="flex flex-col gap-2">
          <div className="flex flex-wrap items-center gap-1.5 text-caption">
            <span className="font-mono font-semibold text-foreground">{result.attrPath}</span>
            <Badge tone="outline" size="sm">
              {result.source}
            </Badge>
            <Badge tone="neutral" size="sm">
              {result.durationMs} ms
            </Badge>
            {result.cached && (
              <Badge tone="success" size="sm">
                cached
              </Badge>
            )}
            {result.truncated && (
              <Badge tone="warning" size="sm">
                truncated
              </Badge>
            )}
          </div>

          {keys.length > 0 && (
            <div className="flex flex-wrap items-center gap-1 text-[11px]">
              <span className="text-muted-foreground">Drill down:</span>
              {keys.map((key) => {
                const segment = /^[A-Za-z_][A-Za-z0-9_-]*$/.test(key) ? key : JSON.stringify(key);
                const nextPath = `${result.attrPath}.${segment}`;
                return (
                  <button
                    key={key}
                    type="button"
                    onClick={() => evaluate(nextPath)}
                    className="rounded border border-border bg-card-muted px-1.5 py-0.5 font-mono text-accent hover:underline"
                  >
                    .{key}
                  </button>
                );
              })}
            </div>
          )}

          <pre className="max-h-80 overflow-auto rounded-md border bg-card-muted p-2.5 font-mono text-[11px] leading-relaxed text-foreground">
            {result.valueJson}
          </pre>

          {result.diagnostics.trim() && (
            <details className="text-[11px] text-muted-foreground">
              <summary className="cursor-pointer hover:text-foreground">Diagnostics</summary>
              <pre className="mt-1 max-h-40 overflow-auto rounded border bg-card-muted p-2 font-mono">
                {result.diagnostics}
              </pre>
            </details>
          )}
        </div>
      )}
    </Card>
  );
}
