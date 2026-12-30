"use client";

import * as React from "react";
import { refresh, TreatServerError } from "@treatjs/client";
import { toast } from "sonner";

import { errorMessage } from "@/components/problem";

/**
 * A control's change to a proposal, one at a time: `run(action, onSuccess)` calls `action`, then
 * `onSuccess`, then refreshes the page. While it runs `pending` holds and further runs are dropped.
 * A conflict refreshes the page, too, as that shows something that is no longer so.
 * A failure lands in `error`, or with `toastErrors` in a toast, for controls with no room to say it.
 */
export function useAction({ toastErrors = false }: { toastErrors?: boolean } = {}) {
  const [pending, setPending] = React.useState(false);
  const [error, setError] = React.useState<string | null>(null);
  const lock = React.useRef(false);
  async function run(action: () => Promise<unknown>, onSuccess?: () => void) {
    if (lock.current) return;
    lock.current = true;
    setPending(true);
    setError(null);
    try {
      await action();
      onSuccess?.();
      await refresh().catch(() => window.location.reload());
    } catch (failure) {
      if (toastErrors) toast.error(errorMessage(failure));
      else setError(errorMessage(failure));
      if (failure instanceof TreatServerError && failure.status === 409) await refresh().catch(() => {});
    } finally {
      lock.current = false;
      setPending(false);
    }
  }
  return { pending, error, run };
}
