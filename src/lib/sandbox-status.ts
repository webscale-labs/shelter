/** The label and badge tone of each status of a sandbox job: a CI check or a flake evaluation. */
export const SANDBOX_STATUS = {
  disabled: { label: "Not run", tone: "neutral" },
  queued: { label: "Queued", tone: "neutral" },
  running: { label: "Running", tone: "warning" },
  passed: { label: "Passed", tone: "success" },
  failed: { label: "Failed", tone: "danger" },
  timed_out: { label: "Timed out", tone: "danger" },
  error: { label: "Error", tone: "danger" },
} as const;

type Status = string | null | undefined;

/** Whether a sandbox job with this status has yet to end. */
export const isPending = (status: Status) => status === "queued" || status === "running";

/**
 * Whether a sandbox job with this status ended by itself. Only then does its build graph say which builds
 * succeeded: before, one that ended may have failed.
 */
export const isSettled = (status: Status) => status === "passed" || status === "failed";

/** Whether a sandbox job with this status has ended and didn't pass. */
export const isFailed = (status: Status) => status === "failed" || status === "timed_out" || status === "error";

/** The badge tone of a change to a file, an output, an input, or a derivation. */
export const CHANGE_TONES = { added: "success", modified: "warning", changed: "warning", updated: "warning", removed: "danger" } as const;
