"use client";

import { useOrigin } from "@/components/shell/clone";
import { Card } from "@/components/ui/card";
import { CopyButton } from "@/components/ui/copy-button";
import { badgeHref, projectHref } from "@/lib/project-route";

const BADGES = [
  { file: "checks.svg", name: "Checks" },
  { file: "closure.svg", name: "Closure size" },
  { file: "reproducible.svg", name: "Reproducible" },
  { file: "cves.svg", name: "CVEs" },
] as const;

/**
 * The project's badges, with the Markdown that shows each in a README. They link to the project's page, as
 * the Flake page needs an account.
 */
export function FlakeBadgesCard({ path }: { path: string }) {
  const origin = useOrigin() ?? "";
  return (
    <Card className="min-w-0 gap-2">
      <h2 className="text-label font-bold text-foreground">Badges</h2>
      <ul className="flex flex-col gap-1">
        {BADGES.map(({ file, name }) => (
          <li key={file} className="flex min-w-0 items-center justify-between gap-2">
            <img src={badgeHref(path, file)} alt={name} height={20} loading="lazy" className="h-5 max-w-full" />
            <CopyButton
              value={`[![${name}](${origin}${badgeHref(path, file)})](${origin}${projectHref(path)})`}
              aria-label={`Copy the Markdown of ${name}`}
              title="Copy Markdown"
            />
          </li>
        ))}
      </ul>
      <p className="text-caption text-muted-foreground">Outside Shelter, only those of public projects have values.</p>
    </Card>
  );
}
