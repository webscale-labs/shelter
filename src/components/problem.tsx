import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";

/**
 * A read that failed, in place of what it would have shown. It takes the message, not the error:
 * the props of a server component are serialized in a development build, and a Treat call's
 * error among them breaks React's Flight stream (`chunk.reason.enqueueModel is not a function`).
 * Pass a failed read on as `errorMessage(error)` or as a `Failed` from `settle`.
 */
export function Problem({ message }: { message: string }) {
  return (
    <Empty className="border border-dashed border-border bg-card">
      <EmptyHeader>
        <EmptyTitle>Nothing to show here</EmptyTitle>
        <EmptyDescription>{message}</EmptyDescription>
      </EmptyHeader>
    </Empty>
  );
}

/** The message of a thrown value. */
export function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/** A read that failed, as its message, which a server component may pass on as a prop (see `Problem`). */
export type Failed = { failed: string };

/** The result of `read`, or its failure as a message. */
export function settle<T>(read: Promise<T>): Promise<T | Failed> {
  return read.catch((error: unknown) => ({ failed: errorMessage(error) }));
}
