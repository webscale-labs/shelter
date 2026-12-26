"use client";

import { useOrigin } from "@/components/shell/clone";
import { Card } from "@/components/ui/card";
import { Snippet } from "@/components/ui/snippet";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { shortId } from "@/lib/format";
import { projectCacheHref, projectHref } from "@/lib/project-route";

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
}: {
  path: string;
  commit: string;
  hasFlake?: boolean;
  hasTack?: boolean;
}) {
  const origin = useOrigin();
  const url = origin === null ? null : flakeUrl(origin, path, commit);
  const host = origin === null ? null : new URL(origin).hostname;
  const repoName = path.split("/").at(-1) || "shelter";
  const tackLines =
    url === null
      ? [""]
      : hasFlake
        ? [`[inputs.${repoName}]`, `url = "${url}"`]
        : [`[inputs.${repoName}]`, `url = "${url}"`, `type = "fetch"`];
  return (
    <Card className="min-w-0 gap-2.5">
      <Tabs defaultValue={hasFlake ? "run" : "tack"} className="min-w-0 gap-2.5">
        <div className="flex min-w-0 flex-wrap items-center gap-2">
          <h2 className="text-label font-bold text-foreground">
            {hasFlake ? "Use this flake" : "Use this pinset"}
          </h2>
          <div className="flex-1" />
          <TabsList variant="segmented" size="lg">
            {hasFlake && <TabsTrigger value="run">Run</TabsTrigger>}
            {hasFlake && <TabsTrigger value="develop">Develop</TabsTrigger>}
            {hasFlake && <TabsTrigger value="input">As an input</TabsTrigger>}
            {(hasTack || hasFlake) && <TabsTrigger value="tack">Tack</TabsTrigger>}
          </TabsList>
        </div>
        {hasFlake && (
          <TabsContent value="run">
            <Snippet prompt>{url === null ? "" : `nix run "${url}"`}</Snippet>
          </TabsContent>
        )}
        {hasFlake && (
          <TabsContent value="develop">
            <Snippet prompt>{url === null ? "" : `nix develop "${url}"`}</Snippet>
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
        The URL pins commit <span className="font-mono">{shortId(commit)}</span>, so the lock file
        records the exact revision.
        {host !== null && (
          <>
            {" "}
            Nix signs in with an API token: add{" "}
            <span className="font-mono">machine {host} password &lt;token&gt;</span> to the netrc
            file that <span className="font-mono">netrc-file</span> in nix.conf names.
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
export function FlakeBinaryCache({ path, publicKey }: { path: string; publicKey: string }) {
  const origin = useOrigin();
  const substituter = origin === null ? null : `${origin}${projectCacheHref(path)}`;
  const label =
    origin === null
      ? "…"
      : `${new URL(origin).host}${projectCacheHref(path).replace(/^\/api\/v1\/projects\//, "/")}`;
  return (
    <Card className="min-w-0 gap-2">
      <h2 className="text-label font-bold text-foreground">Binary cache</h2>
      <div className="flex min-w-0 items-baseline gap-2 text-caption">
        <span className="text-muted-foreground">Substituter</span>
        <div className="flex-1" />
        <span className="truncate font-mono font-bold text-foreground" title={substituter ?? undefined}>
          {label}
        </span>
      </div>
      <div className="flex min-w-0 items-baseline gap-2 text-caption">
        <span className="text-muted-foreground">Public key</span>
        <div className="flex-1" />
        <span className="truncate font-mono font-bold text-foreground" title={publicKey}>
          {publicKey}
        </span>
      </div>
      <div className="mt-1 flex min-w-0 flex-col gap-1.5">
        <Snippet
          lines={[
            `nix.settings.substituters = [ "${substituter ?? ""}" ];`,
            `nix.settings.trusted-public-keys = [ "${publicKey}" ];`,
          ]}
        />
        <p className="text-caption text-muted-foreground">
          Built by CI in sandboxed microVMs from trunk; proposal builds are never pushed here.
        </p>
      </div>
    </Card>
  );
}
