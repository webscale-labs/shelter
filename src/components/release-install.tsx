"use client";

import { useOrigin } from "@/components/shell/clone";
import { Snippet } from "@/components/ui/snippet";

/**
 * `nix profile install` of a release's source archive, a flake, at its absolute URL. Nix fetches
 * it with an API token as the password of a `netrc` entry for this server.
 */
export function NixInstall({ href }: { href: string }) {
  const origin = useOrigin();
  const host = origin === null ? "…" : new URL(origin).hostname;
  return (
    <div className="flex min-w-0 flex-col gap-1.5">
      <Snippet prompt copyButton="text">
        {origin === null ? "" : `nix profile install ${origin}${href}`}
      </Snippet>
      <p className="text-caption text-muted-foreground">
        Nix signs in with an API token: add{" "}
        <span className="font-mono">machine {host} password &lt;token&gt;</span> to the netrc file that{" "}
        <span className="font-mono">netrc-file</span> in nix.conf names.
      </p>
    </div>
  );
}
