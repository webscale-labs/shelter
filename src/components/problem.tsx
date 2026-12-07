import { EmptyState } from "@/components/empty-state";

/**
 * A read that failed, in place of what it would have shown. It takes the message, not the error:
 * the props of a server component are serialized in a development build, and a Treat call's
 * error among them breaks React's Flight stream (`chunk.reason.enqueueModel is not a function`).
 * Pass a failed read on as `errorMessage(error)` or as a `Failed` from `settle`.
 */
export function Problem({ message }: { message: string }) {
  return <EmptyState title="Nothing to show here">{message}</EmptyState>;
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
