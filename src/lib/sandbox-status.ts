/** The label and badge tone of each status of a sandbox job: a CI check or a flake evaluation. */
export const SANDBOX_STATUS = {
  disabled: { label: "Not enabled", tone: "neutral" },
  queued: { label: "Queued", tone: "neutral" },
  running: { label: "Running", tone: "warning" },
  passed: { label: "Passed", tone: "success" },
  failed: { label: "Failed", tone: "danger" },
  timed_out: { label: "Timed out", tone: "danger" },
  error: { label: "Error", tone: "danger" },
} as const;
