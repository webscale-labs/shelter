"use client";

import * as React from "react";
import { TreatServerError } from "@treatjs/client";
import type { MergeSetPlan, MergeSetResult, SetProposal } from "$/proposals/links";
import { mergeSet, planMergeSet } from "$/proposals/rpc";
import { LiningFigures } from "@/components/lining-figures";
import { errorMessage } from "@/components/problem";
import { Button } from "@/components/ui/button";
import { Dialog, DialogClose, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { plural } from "@/lib/format";
import { proposalHref } from "@/lib/project-route";

import { Gate } from "./gate";
import { RepoTag, repoOf } from "./repo-tag";
import { missingToMerge, proposalRef } from "./review-data";
import { useAction } from "./use-action";

const caption = "text-caption text-muted-foreground";

/** What the dialog shows: a plan to confirm, with a `notice` of why it is a new one, or what a merge that stopped did. */
type View = { plan: MergeSetPlan; notice: string | null } | { result: MergeSetResult } | { error: string };

/**
 * Merges proposal `#number` of the project at `path` after the proposals it depends on. The button
 * shows while `offered`; the dialog outlives it, since the dependencies may merge and the proposal
 * itself fail. Once the whole set has merged, the focus moves to the element with the ID
 * `headingId`, as the button is gone.
 */
export function MergeSetControls({ path, number, title, offered, headingId }: {
  path: string; number: number; title: string; offered: boolean; headingId: string;
}) {
  const [open, setOpen] = React.useState(false);
  const [view, setView] = React.useState<View | null>(null);
  const [merged, setMerged] = React.useState(false);
  const [status, setStatus] = React.useState("");
  const action = useAction();
  const loads = React.useRef(0);
  const plan = view && "plan" in view ? view.plan : null;

  async function load(notice: string | null = null) {
    const load = ++loads.current;
    const next = await planMergeSet(path, number).then(
      (plan) => ({ plan, notice }),
      (error: unknown) => ({ error: errorMessage(error) }),
    );
    if (load === loads.current) setView(next);
  }
  function check() {
    setView(null);
    void load();
  }
  async function merge(plan: MergeSetPlan) {
    let count = 0;
    await action.run(async () => {
      try {
        const result = await mergeSet(path, number, plan.proposals.map((proposal) => ({
          path: proposal.path, number: proposal.number, head_commit_id: proposal.head_commit_id ?? "",
        })));
        if (result.failed) setView({ result });
        else {
          count = result.merged.length;
          setMerged(true);
          setOpen(false);
        }
      } catch (error) {
        await load(error instanceof TreatServerError && error.code === "stale-state"
          ? "The proposals changed, so nothing merged. Check the new plan, then merge again."
          : errorMessage(error));
      }
    });
    // Only now, since a screen reader ignores what is behind an open dialog.
    if (count > 0) setStatus(`Merged ${proposals(count)}.`);
  }

  return (
    <>
      {offered && <Button size="sm" onClick={() => { check(); setOpen(true); }}>Merge with dependencies…</Button>}
      <Dialog open={open} onOpenChange={(next) => { if (!action.pending) setOpen(next); }}>
        <DialogContent className="max-h-[calc(100dvh-2rem)] overflow-y-auto"
          finalFocus={merged ? () => document.getElementById(headingId) : undefined}>
          <DialogHeader>
            <DialogTitle>Merge with dependencies</DialogTitle>
            <DialogDescription className="wrap-anywhere">#{number} · {title}</DialogDescription>
          </DialogHeader>
          {view === null ? <p role="status" className="rounded-md border bg-secondary p-3 font-mono text-caption">Preparing merge preview…</p>
            : "error" in view ? <p role="alert" className="text-caption text-destructive">{view.error}</p>
              : "result" in view ? <Result path={path} result={view.result} />
                : <Plan path={path} plan={view.plan} notice={view.notice} />}
          <DialogFooter>
            <DialogClose render={<Button variant="secondary" disabled={action.pending} />}>{view && "result" in view ? "Close" : "Cancel"}</DialogClose>
            <Button status={action.pending || view === null ? "loading" : "idle"} disabled={plan !== null && !plan.ready}
              onClick={() => { if (plan) void merge(plan); else check(); }}>
              {plan ? <LiningFigures>{mergeLabel(plan)}</LiningFigures>
                : view && "result" in view ? "Check the rest" : "Try again"}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
      <p role="status" className="sr-only">{status}</p>
    </>
  );
}

const proposals = (count: number) => `${count} ${plural(count, "proposal")}`;

/** The set stops before the first proposal whose pin has to be updated. */
function mergeLabel({ proposals: all }: MergeSetPlan): string {
  const stop = all.findIndex((proposal) => proposal.pin_update_after);
  return stop > 0 ? `Merge ${stop} of ${proposals(all.length)}` : `Merge ${proposals(all.length)}`;
}

function Plan({ path, plan, notice }: { path: string; plan: MergeSetPlan; notice: string | null }) {
  const count = plan.proposals.length;
  const blocked = plan.proposals.filter((proposal) => proposal.error).length;
  const stops = plan.proposals.filter((proposal) => proposal.pin_update_after).length;
  const summary = blocked > 0
    ? `${blocked} of ${proposals(count)} ${plural(blocked, "isn’t", "aren’t")} ready, so nothing can merge yet.`
    : count === 1 ? "Everything it depends on has merged. It keeps all its changes (rebase)."
      : `${proposals(count)} merge in this order and keep all their changes (rebase).`;
  return (
    <>
      {notice && <p role="alert" className="text-caption wrap-anywhere text-destructive">{notice}</p>}
      <p role="status"><LiningFigures>{summary}</LiningFigures></p>
      <Rows>
        {plan.proposals.map((proposal, index) => {
          const missing = missingToMerge(path, proposal);
          return (
            <Row key={`${proposal.path}#${proposal.number}`} path={path} position={index + 1} proposal={proposal} target={proposal.to_bookmark}>
              {missing.length === 0 ? <Gate pass>Ready to merge</Gate>
                : missing.map((reason) => <Gate key={reason} pass={false}><span className="min-w-0 wrap-anywhere">{reason}</span></Gate>)}
              {proposal.pin_update_after && <li className="wrap-anywhere text-muted-foreground">{proposal.pin_update_after}</li>}
            </Row>
          );
        })}
      </Rows>
      {stops > 0 && <p className={caption}>The set stops before a proposal that pins one that just merged. Merge the rest here again once the check of the new pin passed.</p>}
      <p className={caption}>Proposals that have merged stay merged if a later one fails. Linked issues close when their proposal merges.</p>
    </>
  );
}

function Result({ path, result: { merged, failed, not_tried: rest } }: { path: string; result: MergeSetResult }) {
  const count = merged.length + (failed ? 1 : 0) + rest.length;
  // The set stops there as planned: the pin has to be updated and checked first.
  const paused = failed?.error.code === "pin_update_needed";
  return (
    <>
      <p role="status"><LiningFigures>{`Merged ${merged.length} of ${proposals(count)}. The rest stays open.`}</LiningFigures></p>
      <Rows>
        {merged.map((proposal, index) => (
          <Row key={index} path={path} position={index + 1} proposal={proposal}><Gate pass>Merged</Gate></Row>
        ))}
        {failed && (
          <Row path={path} position={merged.length + 1} proposal={failed.proposal}>
            {paused ? <li className="wrap-anywhere">Waits for its pin: {failed.error.message}</li>
              : <li className="wrap-anywhere text-destructive">Failed: {failed.error.message}</li>}
          </Row>
        )}
        {rest.map((proposal, index) => (
          <Row key={index} path={path} position={merged.length + index + 2} proposal={proposal}><li className="text-muted-foreground">Not tried</li></Row>
        ))}
      </Rows>
      <p className={caption}>What has merged stays merged. {paused ? "Merge the rest once the check of the new pin passed." : "Fix the one that failed, then merge the rest."}</p>
    </>
  );
}

function Rows({ children }: { children: React.ReactNode }) {
  return <ol className="max-h-[50dvh] divide-y overflow-y-auto overscroll-contain rounded-md border">{children}</ol>;
}

/** The proposal at `position` of a set and, as list items, what becomes of it. `path` is the page's project. */
function Row({ path, position, proposal, target, children }: {
  path: string; position: number; proposal: SetProposal; target?: string; children: React.ReactNode;
}) {
  return (
    <li className="flex items-baseline gap-2.5 px-3 py-2.5">
      <span aria-hidden className="min-w-3 font-display text-caption text-muted-foreground">{position}</span>
      <div className="grid min-w-0 flex-1 gap-0.5">
        <a className="focus-ring line-clamp-2 rounded-sm font-semibold wrap-anywhere hover:underline" title={proposal.title}
          href={proposalHref(proposal.path, proposal.number)}>{proposal.title}</a>
        <p className={`${caption} flex flex-wrap items-center gap-x-1.5 wrap-anywhere`}>
          <span>{proposalRef(path, proposal)}{target && ` → ${target}`}</span>
          <RepoTag repo={repoOf(proposal.path)} />
        </p>
        <ul className="grid gap-0.5 text-caption">{children}</ul>
      </div>
    </li>
  );
}
