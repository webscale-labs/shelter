"use client";

import { useOrigin } from "@/components/shell/clone";
import { WithAccount } from "@/components/shell/visiting";
import { Snippet } from "@/components/ui/snippet";
import { shellWord } from "@/lib/commands";
import type { ReleaseDownload } from "$/releases";

/**
 * How to install a release's pinned packages. A package download is the NAR of a Nix output at
 * the release's exact commit, so `nix copy` it from the project's binary cache and install the
 * store path; the source archive installs as a flake at its absolute URL, with an API token as
 * the password of a `netrc` entry for this server. A visitor reads a public project, which needs none.
 */
export function NixInstall({
  href,
  cacheHref,
  packages,
}: {
  href: string | null;
  cacheHref: string;
  packages: ReleaseDownload[];
}) {
  const origin = useOrigin();
  const host = origin === null ? "…" : new URL(origin).hostname;
  const storePaths = packages.flatMap((file) => (file.storePath === null ? [] : [shellWord(file.storePath)]));
  return (
    <div className="flex min-w-0 flex-col gap-3">
      {storePaths.length > 0 && (
        <div className="flex min-w-0 flex-col gap-1.5">
          <span className="text-caption text-muted-foreground">
            Packages, as the NAR of each output at the release's commit:
          </span>
          <Snippet prompt copyButton="text">
            {origin === null
              ? ""
              : `nix copy --from ${shellWord(`${origin}${cacheHref}`)} ${storePaths.join(" ")}\n`}
          </Snippet>
          <p className="text-caption text-muted-foreground">
            Then install it:{" "}
            <span className="font-mono wrap-anywhere">nix profile install {storePaths[0]}</span>
          </p>
        </div>
      )}
      {href !== null && (
        <div className="flex min-w-0 flex-col gap-1.5">
          <span className="text-caption text-muted-foreground">Or install the source archive as a flake:</span>
          <Snippet prompt copyButton="text">
            {origin === null ? "" : `nix profile install ${shellWord(`${origin}${href}`)}`}
          </Snippet>
          <WithAccount>
            <p className="text-caption text-muted-foreground">
              Nix signs in with an API token: add{" "}
              <span className="font-mono">machine {host} password &lt;token&gt;</span> to the netrc file that{" "}
              <span className="font-mono">netrc-file</span> in nix.conf names.
            </p>
          </WithAccount>
        </div>
      )}
    </div>
  );
}
