import type { ProposalCommit } from "$/proposals/dto";
import { cn } from "@/lib/utils";

/**
 * Who signed `commit`: a user with their own key, or this server for a user. Nothing for an
 * unsigned commit. The check mark is only for a signature that the project accepts. `originals`
 * spells out who had signed the changes the server rewrote, which the title always has.
 */
export function CommitSignature({
  commit,
  className,
  originals = false,
}: {
  commit: ProposalCommit;
  className?: string;
  originals?: boolean;
}) {
  if (commit.verified_signer) return <span className={cn("text-success", className)}>✓ signed by {commit.verified_signer}</span>;
  const signature = commit.server_signature;
  if (signature) {
    const before = signature.original_signers.length > 0 ? `originally signed by ${signature.original_signers.join(", ")}` : null;
    return (
      <span className={cn(commit.verified ? "text-success" : "text-warning", className)} title={before ?? undefined}>
        {commit.verified && "✓ "}signed by Shelter{signature.user && ` for ${signature.user}`}
        {!commit.verified && ", not accepted here"}
        {originals && before && <span className="text-muted-foreground"> · {before}</span>}
      </span>
    );
  }
  return commit.signed ? <span className={cn("text-warning", className)}>unverified signature</span> : null;
}
