import type { CommitEffects } from "$/ci_effects";
import type { CommitSummary } from "$/reads";
import { EffectBadge } from "@/components/ci/effect-badge";
import { Time } from "@/components/time";
import { Avatar, AvatarFallback } from "@/components/ui/avatar";
import { Badge } from "@/components/ui/badge";
import { Card } from "@/components/ui/card";
import { ChangeId } from "@/components/ui/change-id";
import { commitAuthor, firstLine, initial } from "@/lib/format";
import { cn } from "@/lib/utils";

/**
 * The change a page shows: its author, change ID, commit ID, the first line of its description,
 * and when it was authored. With `href`, the whole row links there (its description is the link,
 * stretched over the row; the change ID still copies) and ends with "View change →". `effects` is
 * how the effects of the commit went.
 */
export function CommitLine({ commit, href, effects }: { commit: CommitSummary; href?: string; effects?: CommitEffects }) {
  const title = firstLine(commit);
  const author = commitAuthor(commit);
  return (
    <Card
      size="sm"
      className={cn(
        "relative flex-row items-center gap-3 px-3 py-2 text-caption",
        href && "group/commit focus-ring outline-transparent hover:bg-secondary/50 has-[a:focus-visible]:outline-ring",
      )}
    >
      <Avatar size="sm" className="max-sm:hidden">
        <AvatarFallback>{initial(author)}</AvatarFallback>
      </Avatar>
      <span className="shrink-0 font-bold text-foreground max-sm:hidden">{author}</span>
      <ChangeId id={commit.changeId} prefixLength={commit.changePrefixLen} className="relative z-10 shrink-0" />
      <span className="shrink-0 font-mono text-muted-foreground max-md:hidden">
        {commit.commitId.slice(0, Math.max(8, commit.commitPrefixLen))}
      </span>
      {href ? (
        <a
          href={href}
          title={commit.description}
          className="min-w-0 flex-1 truncate text-foreground outline-none after:absolute after:inset-0 after:rounded-[inherit]"
        >
          {title}
        </a>
      ) : (
        <span title={commit.description} className="min-w-0 flex-1 truncate text-foreground">
          {title}
        </span>
      )}
      {commit.conflicted && (
        <Badge tone="warning" size="sm">
          Conflicted
        </Badge>
      )}
      {effects && (
        <span className={cn("shrink-0", href && "max-sm:hidden")}>
          <EffectBadge effects={effects} />
        </span>
      )}
      <Time value={commit.author.timestamp} format="narrow" className="shrink-0 text-muted-foreground" />
      {href && (
        <span aria-hidden className="shrink-0 text-accent group-hover/commit:text-accent-hover">
          View change →
        </span>
      )}
    </Card>
  );
}
