"use client";

import * as React from "react";
import {
  type BinaryCacheGcStatus,
  binaryCacheGcPreview,
  projectDevShellCacheSetting,
  runBinaryCacheGc,
  setProjectDevShellCache,
} from "$/ci_cache";
import type { BinaryCacheSummary } from "$/reads";
import { errorMessage } from "@/components/problem";
import { useLoad, useTask } from "@/components/requests";
import { useOrigin } from "@/components/shell/clone";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogTrigger,
} from "@/components/ui/alert-dialog";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { CopyTextButton } from "@/components/ui/copy-button";
import { Snippet } from "@/components/ui/snippet";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { nixAttrPath, nixString, shellWord, tomlKey, tomlString } from "@/lib/commands";
import { formatSize, plural, shortId } from "@/lib/format";
import { changeHref, flakeUrl, projectCacheHref } from "@/lib/project-route";

/**
 * How to run, develop with, or depend on this project. Nix reads it over the project's Git Smart
 * HTTP endpoint, which takes an API token, so the caption names the netrc entry Nix needs.
 */
export function UseFlake({ path, commit, hasFlake, hasTack, cachePublicKey }: {
  path: string;
  commit: string;
  hasFlake: boolean;
  hasTack: boolean;
  cachePublicKey: string;
}) {
  const origin = useOrigin();
  const url = origin === null ? null : flakeUrl(origin, path, commit);
  const repoName = path.split("/").at(-1) || "shelter";
  const fetchOnly = hasFlake ? [] : ['type = "fetch"'];
  const nixCommand = (command: string) =>
    origin === null || url === null
      ? ""
      : `nix ${command} --extra-substituters ${shellWord(`${origin}${projectCacheHref(path)}`)}`
        + ` --extra-trusted-public-keys ${shellWord(cachePublicKey)} ${shellWord(url)}`;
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
          <>
            <TabsContent value="develop">
              <RunCommand shl={`shl dev ${shellWord(path)}`} nix={nixCommand("develop")} />
            </TabsContent>
            <TabsContent value="run">
              <RunCommand shl={`shl nix run ${shellWord(path)}`} nix={nixCommand("run")} />
            </TabsContent>
            <TabsContent value="input">
              <Snippet lines={[url === null ? "" : `${nixAttrPath(["inputs", repoName, "url"])} = ${nixString(url)};`]} />
            </TabsContent>
          </>
        )}
        <TabsContent value="tack">
          <div className="flex min-w-0 flex-col gap-2">
            <Snippet lines={url === null ? [""] : [`[inputs.${tomlKey(repoName)}]`, `url = ${tomlString(url)}`, ...fetchOnly]} />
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
                      `[inputs.${tomlKey(repoName)}]`,
                      `url = ${tomlString(`shelter:${path}`)}`,
                      ...fetchOnly,
                    ]}
                  />
                </div>
              </details>
            )}
          </div>
        </TabsContent>
      </Tabs>
      <p className="text-caption text-muted-foreground">
        The raw Nix URL pins commit <span className="font-mono">{shortId(commit)}</span>.
        {origin !== null && (
          <>
            {" "}
            Without <span className="font-mono">shl</span>, add{" "}
            <span className="font-mono">machine {new URL(origin).hostname} password &lt;token&gt;</span> to your{" "}
            <span className="font-mono">netrc-file</span>.
          </>
        )}
      </p>
    </Card>
  );
}

/** A command of the CLI, and what it runs with Nix. */
function RunCommand({ shl, nix }: { shl: string; nix: string }) {
  return (
    <div className="flex min-w-0 flex-col gap-2">
      <Snippet prompt>{shl}</Snippet>
      <details className="text-caption">
        <summary className="cursor-pointer text-muted-foreground hover:text-foreground">
          Or run directly with Nix and this project&apos;s binary cache
        </summary>
        <div className="mt-1.5">
          <Snippet prompt>{nix}</Snippet>
        </div>
      </details>
    </div>
  );
}

/**
 * The project's signed Nix binary cache: its substituter URL and public key, how to set them up, its
 * latest builds, and for maintainers what it keeps.
 */
export function FlakeBinaryCache({ path, publicKey, summary }: {
  path: string;
  publicKey: string;
  summary: BinaryCacheSummary;
}) {
  const origin = useOrigin();
  const substituter = origin === null ? null : `${origin}${projectCacheHref(path)}`;
  const label =
    origin === null
      ? "…"
      : `${new URL(origin).host}${projectCacheHref(path).replace(/^\/api\/v1\/projects\//, "/")}`;
  const url = substituter ?? "";
  const configs = [
    ["nixos", "NixOS", [
      `nix.settings.extra-substituters = [ "${url}" ];`,
      `nix.settings.extra-trusted-public-keys = [ "${publicKey}" ];`,
    ]],
    ["nixconf", "nix.conf", [
      `extra-substituters = ${url}`,
      `extra-trusted-public-keys = ${publicKey}`,
    ]],
    ["flake", "flake.nix", [
      "nixConfig = {",
      `  extra-substituters = [ "${url}" ];`,
      `  extra-trusted-public-keys = [ "${publicKey}" ];`,
      "};",
    ]],
    ["ncro", "ncro", [
      "[[upstreams]]",
      `name = "${path.replace("/", "-")}"`,
      `url = "${url}"`,
      `public_keys = ["${publicKey}"]`,
    ]],
  ] as const;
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
          {configs.map(([value, title]) => (
            <TabsTrigger key={value} value={value} className="flex-auto px-1.5">{title}</TabsTrigger>
          ))}
        </TabsList>
        {configs.map(([value, , lines]) => (
          <TabsContent key={value} value={value}>
            <Snippet lines={[...lines]} />
          </TabsContent>
        ))}
      </Tabs>
      {summary.recentBuilds.length > 0 && (
        <details className="text-caption">
          <summary className="cursor-pointer text-muted-foreground hover:text-foreground">
            Recent cached builds ({summary.recentBuilds.length})
          </summary>
          <ul className="mt-1.5 divide-y divide-border rounded-md border bg-card-muted">
            {summary.recentBuilds.map((build) => {
              const command = substituter ? `nix copy --from ${shellWord(substituter)} ${shellWord(build.storePath)}` : null;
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
                  {command && (
                    <CopyTextButton
                      value={command}
                      className="shrink-0 rounded border border-border bg-card px-1.5 py-0.5 text-[11px] text-muted-foreground hover:text-foreground"
                      title={`Copy: ${command}`}
                    >
                      copy
                    </CopyTextButton>
                  )}
                </li>
              );
            })}
          </ul>
        </details>
      )}
      {summary.narCount > 0 && <BinaryCacheRetention path={path} />}
      <DevShellCacheToggle path={path} />
    </Card>
  );
}

/** Whether the cache gets the default dev shell. Shows nothing if that can't be read. */
function DevShellCacheToggle({ path }: { path: string }) {
  const { data: setting, setData: setSetting } = useLoad(() => projectDevShellCacheSetting(path), [path]);
  const { busy, error, run } = useTask();
  if (!setting) return null;
  const enabled = setting.cacheDevShells;

  return (
    <div className="flex min-w-0 flex-col gap-1 border-t border-border/60 pt-2 text-caption">
      <div className="flex min-w-0 items-center justify-between gap-2">
        <span className="text-muted-foreground">
          Pre-warm <span className="font-mono text-foreground">devShells.default</span>
        </span>
        {setting.canMaintain ? (
          <Button
            type="button"
            size="sm"
            variant="secondary"
            disabled={busy}
            onClick={() => void run(async () => setSetting(await setProjectDevShellCache(path, !enabled)))}
          >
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
  const [keepBuilds, setKeepBuilds] = React.useState(10);
  const [status, setStatus] = React.useState<BinaryCacheGcStatus | null>(null);
  const [message, setMessage] = React.useState<string | null>(null);
  const [busy, setBusy] = React.useState(false);
  const [confirming, setConfirming] = React.useState(false);
  // Counts the previews asked for, because an earlier one can answer last.
  const latest = React.useRef(0);

  // The button says what the preview counted, so there is none without the preview of the selection.
  const loadPreview = (keep: number) => {
    const asked = ++latest.current;
    setStatus(null);
    binaryCacheGcPreview(path, keep).then(
      (preview) => {
        if (asked === latest.current) setStatus(preview);
      },
      (failure: unknown) => {
        if (asked === latest.current) setMessage(errorMessage(failure));
      },
    );
  };

  const collect = async () => {
    if (status === null) return;
    setConfirming(false);
    setBusy(true);
    setMessage(null);
    try {
      const { removedNars, keptNars } = await runBinaryCacheGc(path, status.keepTrunkBuilds, status.reclaimableNars);
      setMessage(`Deleted ${removedNars} ${plural(removedNars, "NAR")}; ${keptNars} protected.`);
    } catch (failure) {
      setMessage(errorMessage(failure));
    }
    setBusy(false);
    loadPreview(keepBuilds);
  };

  const reclaimable = status ? `${status.reclaimableNars} ${plural(status.reclaimableNars, "NAR")}` : "";

  return (
    <details
      className="text-caption"
      onToggle={(event) => {
        if (event.currentTarget.open && status === null) loadPreview(keepBuilds);
      }}
    >
      <summary className="cursor-pointer text-muted-foreground hover:text-foreground">
        Cache retention & garbage collection
      </summary>
      <div className="mt-2 flex flex-col gap-2 rounded-md border bg-card-muted p-2.5">
        <label className="flex flex-wrap items-center gap-1.5 text-muted-foreground">
          <span>Keep releases + last</span>
          <select
            value={keepBuilds}
            disabled={busy}
            onChange={(event) => {
              const next = Number(event.target.value);
              setKeepBuilds(next);
              setMessage(null);
              loadPreview(next);
            }}
            className="h-6 rounded border border-input bg-background px-1.5 font-mono text-caption text-foreground"
          >
            {[3, 5, 10, 20, 50].map((count) => <option key={count} value={count}>{count}</option>)}
          </select>
          <span>trunk builds</span>
        </label>
        {status && (
          <p className="text-muted-foreground">
            <span className="font-mono font-semibold text-foreground">{status.reclaimableNars}</span>{" "}
            reclaimable ·{" "}
            <span className="font-mono font-semibold text-foreground">{status.protectedNars}</span>{" "}
            protected across {status.protectedCommits} {plural(status.protectedCommits, "commit")}.
          </p>
        )}
        {status?.canMaintain && status.reclaimableNars > 0 && (
          <AlertDialog open={confirming} onOpenChange={setConfirming}>
            <AlertDialogTrigger
              render={<Button type="button" size="sm" variant="secondary" className="self-start" disabled={busy} />}
            >
              {busy ? "Deleting…" : `Delete ${reclaimable}…`}
            </AlertDialogTrigger>
            <AlertDialogContent>
              <AlertDialogHeader>
                <AlertDialogTitle>Delete {reclaimable} from the binary cache?</AlertDialogTitle>
                <AlertDialogDescription>
                  Releases, trunk, and the last {keepBuilds} trunk builds keep what they need. Nix rebuilds the rest
                  when someone needs it.
                </AlertDialogDescription>
              </AlertDialogHeader>
              <AlertDialogFooter>
                <AlertDialogCancel>Keep</AlertDialogCancel>
                <AlertDialogAction onClick={() => void collect()}>Delete {reclaimable}</AlertDialogAction>
              </AlertDialogFooter>
            </AlertDialogContent>
          </AlertDialog>
        )}
        {!status && !message && <p className="text-muted-foreground">Counting…</p>}
        {message && <p className="text-foreground">{message}</p>}
      </div>
    </details>
  );
}
