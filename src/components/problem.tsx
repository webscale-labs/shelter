import { TreatServerError } from "@treatjs/client";
import { EmptyState } from "@/components/empty-state";

/**
 * A read that failed, in place of what it would have shown. It takes the message, not the error:
 * the props of a server component are serialized in a development build, and a Treat call's
 * error among them breaks React's Flight stream (`chunk.reason.enqueueModel is not a function`).
 * Pass a failed read on as `errorMessage(error)` or as a `Failed` from `settle`.
 */
export function Problem({ message }: { message: string }) {
  return (
    <EmptyState title="Nothing to show here">
      <span className="wrap-anywhere">{message}</span>
    </EmptyState>
  );
}

export function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/** A read that failed, as its message, which a server component may pass on as a prop (see `Problem`). */
export type Failed = { failed: string };

/**
 * The message of `error` when it is how a call to the server failed: the server answered with an
 * error, or the call broke (`TreatHostError`). Throws anything else again, so that a fault of the page
 * is not shown as a failed read. One such error is the end of the render, when the browser left
 * before the page was complete: a page that went on would ask the server for more.
 */
export function callFailure(error: unknown): string {
  if (error instanceof TreatServerError || (error instanceof Error && error.name === "TreatHostError")) return error.message;
  throw error;
}

export function settle<T>(read: Promise<T>): Promise<T | Failed> {
  return read.catch((error: unknown) => ({ failed: callFailure(error) }));
}
