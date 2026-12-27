"use client";

import * as React from "react";
import {
  type BinaryCacheGcStatus,
  binaryCacheGcPreview,
  projectDevShellCacheSetting,
  runBinaryCacheGc,
  setProjectDevShellCache,
} from "$/ci_automation";
import type { BinaryCacheSummary } from "$/reads";
import { useOrigin } from "@/components/shell/clone";
import { errorMessage } from "@/components/problem";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Snippet } from "@/components/ui/snippet";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { formatSize, plural, shortId } from "@/lib/format";
import { changeHref, projectCacheHref, projectHref } from "@/lib/project-route";

/** The flake URL of the project at `path`, pinned to `commit`: `git+https://host/owner/name.git?rev=…`. */
function flakeUrl(origin: string, path: string, commit: string): string {
  return `git+${origin}${projectHref(path)}.git?rev=${commit}`;
}

/**
 * How to run, develop with, or depend on this project. Nix reads it over the project's Git Smart
 * HTTP endpoint, which takes an API token, so the caption names the netrc entry Nix needs.
 */
export function UseFlake({
  path,
  commit,
  hasFlake = true,
  hasTack = false,
  cachePublicKey,
}: {
  path: string;
  commit: string;
  hasFlake?: boolean;
  hasTack?: boolean;
  cachePublicKey?: string;
}) {
  const origin = useOrigin();
  const url = origin === null ? null : flakeUrl(origin, path, commit);
  const host = origin === null ? null : new URL(origin).hostname;
  const substituter = origin === null ? null : `${origin}${projectCacheHref(path)}`;
  const cacheFlags =
    substituter !== null && cachePublicKey
      ? ` --extra-substituters "${substituter}" --extra-trusted-public-keys "${cachePublicKey}"`
      : "";
  const repoName = path.split("/").at(-1) || "shelter";
  const tackLines =
    url === null
      ? [""]
      : hasFlake
        ? [`[inputs.${repoName}]`, `url = "${url}"`]
        : [`[inputs.${repoName}]`, `url = "${url}"`, `type = "fetch"`];
  return (
    <Card className="min-w-0 gap-2.5">
      <Tabs defaultValue={hasFlake ? "develop" : "tack"} className="min-w-0 gap-2.5">
        <div className="flex min-w-0 flex-wrap items-center gap-2">
          <h2 className="text-label font-bold text-foreground">
            {hasFlake ? "Use this flake" : "Use this pinset"}
          </h2>
          <div className="flex-1" />
          <TabsList variant="segmented" size="lg">
            {hasFlake && <TabsTrigger value="develop">Develop</TabsTrigger>}
            {hasFlake && <TabsTrigger value="run">Run</TabsTrigger>}
            {hasFlake && <TabsTrigger value="input">As an input</TabsTrigger>}
            {(hasTack || hasFlake) && <TabsTrigger value="tack">Tack</TabsTrigger>}
          </TabsList>
        </div>
        {hasFlake && (
          <TabsContent value="develop">
            <div className="flex min-w-0 flex-col gap-2">
              <Snippet prompt>{`shl dev ${path}`}</Snippet>
              <details className="text-caption">
                <summary className="cursor-pointer text-muted-foreground hover:text-foreground">
                  Or run directly with Nix (pre-configured with this project&apos;s binary cache)
                </summary>
                <div className="mt-1.5">
                  <Snippet prompt>{url === null ? "" : `nix develop${cacheFlags} "${url}"`}</Snippet>
                </div>
              </details>
            </div>
          </TabsContent>
        )}
        {hasFlake && (
          <TabsContent value="run">
            <div className="flex min-w-0 flex-col gap-2">
              <Snippet prompt>{`shl nix run ${path}`}</Snippet>
              <details className="text-caption">
                <summary className="cursor-pointer text-muted-foreground hover:text-foreground">
                  Or run directly with Nix (pre-configured with this project&apos;s binary cache)
                </summary>
                <div className="mt-1.5">
                  <Snippet prompt>{url === null ? "" : `nix run${cacheFlags} "${url}"`}</Snippet>
                </div>
              </details>
            </div>
          </TabsContent>
        )}
        {hasFlake && (
          <TabsContent value="input">
            <Snippet lines={url === null ? [""] : [`inputs.${repoName}.url = "${url}";`]} />
          </TabsContent>
        )}
        <TabsContent value="tack">
          <div className="flex min-w-0 flex-col gap-2">
            <Snippet lines={tackLines} />
            {origin !== null && (
              <details className="text-caption">
                <summary className="cursor-pointer text-muted-foreground">
                  Or use a Tack shorturl for this server
                </summary>
                <div className="mt-1.5">
                  <Snippet
                    lines={[
                      "[shorturls]",
                      `shelter = "git+${origin}/{path}.git"`,
                      "",
                      `[inputs.${repoName}]`,
                      `url = "shelter:${path}"`,
                      ...(hasFlake ? [] : ['type = "fetch"']),
                    ]}
                  />
                </div>
              </details>
            )}
          </div>
        </TabsContent>
      </Tabs>
      <p className="text-caption text-muted-foreground">
        <span className="font-mono">shl dev</span> and <span className="font-mono">shl nix run</span>{" "}
        automatically wire this project&apos;s binary cache and a temporary scoped netrc file. The
        raw Nix URL pins commit <span className="font-mono">{shortId(commit)}</span>.
        {host !== null && (
          <>
            {" "}
            Without <span className="font-mono">shl</span>, add{" "}
            <span className="font-mono">machine {host} password &lt;token&gt;</span> to your{" "}
            <span className="font-mono">netrc-file</span>.
          </>
        )}
      </p>
    </Card>
  );
}

/**
 * The project's signed Nix binary cache: the substituter URL and the key line an operator adds to
 * `trusted-public-keys`, which the server hands over with the flake so the page never tells the
 * reader to go find it in the startup log.
 */
export function FlakeBinaryCache({
  path,
  publicKey,
  summary,
}: {
  path: string;
  publicKey: string;
  summary: BinaryCacheSummary;
}) {
  const origin = useOrigin();
  const [copiedPath, setCopiedPath] = React.useState<string | null>(null);
  const substituter = origin === null ? null : `${origin}${projectCacheHref(path)}`;
  const label =
    origin === null
      ? "…"
      : `${new URL(origin).host}${projectCacheHref(path).replace(/^\/api\/v1\/projects\//, "/")}`;
  const cacheName = path.replace("/", "-");
  return (
    <Card className="min-w-0 gap-2.5">
      <div className="flex min-w-0 flex-wrap items-center gap-1.5">
        <h2 className="text-label font-bold text-foreground">Binary cache</h2>
        {summary.narCount > 0 && (
          <Badge tone="outline" size="sm">
            {summary.narCount} {plural(summary.narCount, "NAR")}
          </Badge>
        )}
        {summary.buildCount > 0 && (
          <Badge tone="outline" size="sm">
            {summary.buildCount} {plural(summary.buildCount, "build")} · {formatSize(summary.buildsBytes)}
          </Badge>
        )}
      </div>
      <div className="flex min-w-0 items-baseline gap-2 text-caption">
        <span className="text-muted-foreground">Substituter</span>
        <div className="flex-1" />
        <span className="truncate font-mono font-bold text-foreground" title={substituter ?? undefined}>
          {label}
        </span>
      </div>
      <div className="flex min-w-0 items-baseline gap-2 text-caption">
        <span className="shrink-0 text-muted-foreground">Public key</span>
        <div className="flex-1" />
        <span className="truncate font-mono font-bold text-foreground" title={publicKey}>
          {publicKey}
        </span>
      </div>
      <Tabs defaultValue="nixos" className="mt-0.5 min-w-0 gap-2">
        <TabsList variant="segmented" size="default" className="w-full">
          <TabsTrigger value="nixos" className="flex-auto px-1.5">NixOS</TabsTrigger>
          <TabsTrigger value="nixconf" className="flex-auto px-1.5">nix.conf</TabsTrigger>
          <TabsTrigger value="flake" className="flex-auto px-1.5">flake.nix</TabsTrigger>
          <TabsTrigger value="ncro" className="flex-auto px-1.5">ncro</TabsTrigger>
        </TabsList>
        <TabsContent value="nixos">
          <Snippet
            lines={[
              `nix.settings.extra-substituters = [ "${substituter ?? ""}" ];`,
              `nix.settings.extra-trusted-public-keys = [ "${publicKey}" ];`,
            ]}
          />
        </TabsContent>
        <TabsContent value="nixconf">
          <Snippet
            lines={[
              `extra-substituters = ${substituter ?? ""}`,
              `extra-trusted-public-keys = ${publicKey}`,
            ]}
          />
        </TabsContent>
        <TabsContent value="flake">
          <Snippet
            lines={[
              "nixConfig = {",
              `  extra-substituters = [ "${substituter ?? ""}" ];`,
              `  extra-trusted-public-keys = [ "${publicKey}" ];`,
              "};",
            ]}
          />
        </TabsContent>
        <TabsContent value="ncro">
          <Snippet
            lines={[
              `[[upstreams]]`,
              `name = "${cacheName}"`,
              `url = "${substituter ?? ""}"`,
              `public_keys = ["${publicKey}"]`,
            ]}
          />
        </TabsContent>
      </Tabs>
      {summary.recentBuilds.length > 0 && (
        <details className="text-caption">
          <summary className="cursor-pointer text-muted-foreground hover:text-foreground">
            Recent cached builds ({summary.recentBuilds.length})
          </summary>
          <ul className="mt-1.5 divide-y divide-border rounded-md border bg-card-muted">
            {summary.recentBuilds.map((build) => {
              const cmd = substituter ? `nix copy --from ${substituter} ${build.storePath}` : null;
              return (
                <li
                  key={`${build.commitId}:${build.system}:${build.attr}`}
                  className="flex min-w-0 items-center gap-2 px-2 py-1.5 font-mono"
                >
                  <div className="flex min-w-0 flex-1 flex-col">
                    <span className="truncate font-semibold text-foreground" title={build.storePath}>
                      {build.attr}
                    </span>
                    <span className="text-[11px] text-muted-foreground">
                      {build.system} · {formatSize(build.narSize)} ·{" "}
                      <a href={changeHref(path, build.commitId)} className="hover:text-foreground hover:underline">
                        {shortId(build.commitId)}
                      </a>
                    </span>
                  </div>
                  {cmd && (
                    <button
                      type="button"
                      onClick={() => {
                        void navigator.clipboard.writeText(cmd).then(() => {
                          setCopiedPath(build.storePath);
                          window.setTimeout(() => setCopiedPath(null), 1600);
                        });
                      }}
                      className="shrink-0 rounded border border-border bg-card px-1.5 py-0.5 text-[11px] text-muted-foreground hover:text-foreground"
                      title={`Copy: ${cmd}`}
                    >
                      {copiedPath === build.storePath ? "copied ✓" : "copy"}
                    </button>
                  )}
                </li>
              );
            })}
          </ul>
        </details>
      )}
      {summary.narCount > 0 && <BinaryCacheRetention path={path} />}
      <DevShellCacheToggle path={path} />
      <p className="text-caption text-muted-foreground">
        Built by CI in sandboxed microVMs from trunk; proposal builds are never pushed here.
      </p>
    </Card>
  );
}

function DevShellCacheToggle({ path }: { path: string }) {
  const [enabled, setEnabled] = React.useState<boolean | null>(null);
  const [canMaintain, setCanMaintain] = React.useState(false);
  const [busy, setBusy] = React.useState(false);
  const [error, setError] = React.useState<string | null>(null);

  React.useEffect(() => {
    let cancelled = false;
    projectDevShellCacheSetting(path).then(
      (res) => {
        if (cancelled) return;
        setEnabled(res.cacheDevShells);
        setCanMaintain(res.canMaintain);
      },
      () => {
        // Non-fatal; hide toggle when unauthenticated or unreachable.
      },
    );
    return () => {
      cancelled = true;
    };
  }, [path]);

  if (enabled === null) return null;

  const toggle = () => {
    const next = !enabled;
    setBusy(true);
    setError(null);
    setProjectDevShellCache(path, next).then(
      (res) => {
        setEnabled(res.cacheDevShells);
        setBusy(false);
      },
      (err: unknown) => {
        setError(errorMessage(err));
        setBusy(false);
      },
    );
  };

  return (
    <div className="flex min-w-0 flex-col gap-1 border-t border-border/60 pt-2 text-caption">
      <div className="flex min-w-0 items-center justify-between gap-2">
        <span className="text-muted-foreground">
          Pre-warm <span className="font-mono text-foreground">devShells.default</span>
        </span>
        {canMaintain ? (
          <Button type="button" size="sm" variant="secondary" disabled={busy} onClick={toggle}>
            {busy ? "Saving…" : enabled ? "On" : "Off"}
          </Button>
        ) : (
          <Badge tone={enabled ? "success" : "neutral"} size="sm">
            {enabled ? "cached" : "off"}
          </Badge>
        )}
      </div>
      {error && <p className="text-destructive">{error}</p>}
    </div>
  );
}

function BinaryCacheRetention({ path }: { path: string }) {
  const [open, setOpen] = React.useState(false);
  const [keepBuilds, setKeepBuilds] = React.useState(10);
  const [status, setStatus] = React.useState<BinaryCacheGcStatus | null>(null);
  const [message, setMessage] = React.useState<string | null>(null);
  const [busy, setBusy] = React.useState(false);

  const loadPreview = React.useCallback(
    (keep: number, preserveMessage = false) => {
      setBusy(true);
      if (!preserveMessage) setMessage(null);
      binaryCacheGcPreview(path, keep).then(
        (res) => {
          setStatus(res);
          setBusy(false);
        },
        (err: unknown) => {
          setMessage(errorMessage(err));
          setBusy(false);
        },
      );
    },
    [path],
  );

  const runGc = () => {
    setBusy(true);
    setMessage(null);
    runBinaryCacheGc(path, keepBuilds).then(
      (res) => {
        setMessage(
          `Reclaimed ${res.removedNars} ${plural(res.removedNars, "NAR")}; ${res.keptNars} protected.`,
        );
        loadPreview(keepBuilds, true);
      },
      (err: unknown) => {
        setMessage(errorMessage(err));
        setBusy(false);
      },
    );
  };

  return (
    <details
      className="text-caption"
      open={open}
      onToggle={(event) => {
        const next = (event.currentTarget as HTMLDetailsElement).open;
        setOpen(next);
        if (next && status === null) loadPreview(keepBuilds);
      }}
    >
      <summary className="cursor-pointer text-muted-foreground hover:text-foreground">
        Cache retention & garbage collection
      </summary>
      <div className="mt-2 flex flex-col gap-2 rounded-md border bg-card-muted p-2.5">
        <div className="flex flex-wrap items-center gap-2">
          <label className="flex items-center gap-1.5 text-muted-foreground">
            <span>Keep releases + last</span>
            <select
              value={keepBuilds}
              onChange={(event) => {
                const next = Number(event.target.value);
                setKeepBuilds(next);
                loadPreview(next);
              }}
              className="h-6 rounded border border-input bg-background px-1.5 font-mono text-caption text-foreground"
            >
              {[3, 5, 10, 20, 50].map((n) => (
                <option key={n} value={n}>
                  {n}
                </option>
              ))}
            </select>
            <span>trunk builds</span>
          </label>
        </div>
        {status && (
          <p className="text-muted-foreground">
            <span className="font-mono font-semibold text-foreground">{status.reclaimableNars}</span>{" "}
            reclaimable ·{" "}
            <span className="font-mono font-semibold text-foreground">{status.protectedNars}</span>{" "}
            protected across {status.protectedCommits} {plural(status.protectedCommits, "commit")}.
          </p>
        )}
        {status?.canMaintain && status.reclaimableNars > 0 && (
          <Button
            type="button"
            size="sm"
            variant="secondary"
            disabled={busy}
            onClick={runGc}
            className="self-start"
          >
            {busy ? "Reclaiming…" : `Reclaim ${status.reclaimableNars} ${plural(status.reclaimableNars, "NAR")}`}
          </Button>
        )}
        {message && <p className="text-foreground">{message}</p>}
      </div>
    </details>
  );
}
