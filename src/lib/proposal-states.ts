import type { ProposalState } from "$/enums";

/** How each proposal state reads: its label, and the tone of its badge. */
export const PROPOSAL_STATES: Record<ProposalState, { label: string; tone: "warning" | "accent" | "success" | "neutral" }> = {
  draft: { label: "Draft", tone: "warning" },
  open: { label: "Open", tone: "accent" },
  merged: { label: "Merged", tone: "success" },
  closed: { label: "Closed", tone: "neutral" },
};
