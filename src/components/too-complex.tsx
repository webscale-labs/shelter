import type { DiffView } from "$/reads";
import { EmptyState } from "@/components/empty-state";
import { Snippet } from "@/components/ui/snippet";
import { shortId } from "@/lib/format";

/**
 * In place of a diff that the server doesn't compute (`DiffView.tooComplex`), with the command that
 * shows it in a clone. `interdiff`: the diff compares two versions of one change. `since`: it covers
 * the commits after this one, where no single commit is its base.
 */
export function TooComplex({ diff, interdiff = false, since }: { diff: Pick<DiffView, "from" | "commit">; interdiff?: boolean; since?: string }) {
  const to = shortId(diff.commit.commitId);
  const command = diff.from
    ? `jj ${interdiff ? "interdiff" : "diff"} --from ${shortId(diff.from.commitId)} --to ${to}`
    : `jj diff -r ${since ? `${shortId(since)}..${to}` : to}`;
  return (
    <EmptyState title="Too complex to compare here" action={<Snippet prompt className="w-full text-start" lines={[command]} />}>
      These changes merge more versions than this server compares. To see them, run this in a clone of the project:
    </EmptyState>
  );
}
