"use client";

import * as React from "react";
import XIcon from "@hugeicons/core-free-icons/Cancel01Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import type { CheckStatus } from "$/ci";
import type { ProposalLinkKind } from "$/enums";
import type { ProposalLink, ProposalLinks } from "$/proposals/links";
import { type ProposalPinsView, proposalPins, updateProposalPin } from "$/proposals/pins";
import { addProposalLink, removeHiddenProposalLinks, removeProposalLink } from "$/proposals/rpc";
import { errorMessage } from "@/components/problem";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { proposalHref } from "@/lib/project-route";
import { PROPOSAL_STATES } from "@/lib/proposal-states";
import { cn } from "@/lib/utils";

import { RepoTag, repoOf } from "./repo-tag";
import { hiddenProposals, isActiveState, linkGroups, proposalRef } from "./review-data";
import { useAction } from "./use-action";

const caption = "text-caption text-muted-foreground";

const KINDS: Record<ProposalLinkKind, string> = { depends_on: "Depends on", related: "Related to" };

const CHECKS: Record<CheckStatus, string> = {
  queued: "Checks queued",
  running: "Checks running",
  passed: "Checks passed",
  failed: "Checks failed",
  timed_out: "Checks timed out",
  error: "Checks could not run",
};

/**
 * The links of proposal `#number` of the project at `path`, in both directions. With `editable`
 * the viewer can add links and remove the proposal's own ones.
 */
export function LinkedProposals({ path, number, links, editable }: {
  path: string; number: number; links: ProposalLinks; editable: boolean;
}) {
  const heading = React.useRef<HTMLHeadingElement>(null);
  const [status, setStatus] = React.useState("");
  const [pins, setPins] = React.useState<ProposalPinsView | null>(null);
  const [pinsError, setPinsError] = React.useState<string | null>(null);
  const loads = React.useRef(0);
  const pinAction = useAction({ toastErrors: true });

  const loadPins = React.useCallback(() => {
    const load = ++loads.current;
    proposalPins(path, number).then(
      (data) => {
        if (load !== loads.current) return;
        setPins(data);
        setPinsError(null);
      },
      (error: unknown) => {
        if (load === loads.current) setPinsError(errorMessage(error));
      },
    );
  }, [path, number]);
  // A link that was added or removed changes what the pins say, too.
  React.useEffect(() => {
    loadPins();
    return () => {
      loads.current += 1;
    };
  }, [loadPins, links]);

  const notablePins = pins?.pins.filter((p) => p.status !== "branch") ?? [];
  const groups = linkGroups(links);
  const problems = [
    ...(pinsError ? [`The pinned inputs could not be loaded: ${pinsError}`] : []),
    ...(pins?.warnings ?? []),
  ];
  const hasPins = notablePins.length > 0 || problems.length > 0;
  if (groups.length === 0 && !hasPins && !editable) return null;
  return (
    <Card className="gap-3 p-3.5">
      <h2 ref={heading} tabIndex={-1} className="font-semibold outline-none">Linked proposals</h2>
      {hasPins && (
        <section aria-label="Pinned inputs" className="grid gap-1.5">
          <h3 className={cn(caption, "font-bold")}>Pinned in flake.lock</h3>
          {problems.map((problem) => <p key={problem} className="text-caption wrap-anywhere text-warning">{problem}</p>)}
          <ul className="grid gap-2">
            {notablePins.map((pin) => (
              <li key={pin.input} className="grid gap-1 text-caption">
                <div className="flex flex-wrap items-center justify-between gap-1.5">
                  <span className="min-w-0 wrap-anywhere">
                    <span className="font-mono font-semibold">{pin.input}</span>:{" "}
                    {pin.proposal_number !== null ? (
                      <a className="hover:underline" href={proposalHref(pin.project_path, pin.proposal_number)}>
                        {pin.summary}
                      </a>
                    ) : (
                      pin.summary
                    )}
                  </span>
                  <div className="flex flex-wrap items-center gap-1">
                    {pin.can_update && editable && (
                      <Button
                        type="button"
                        size="sm"
                        variant="secondary"
                        disabled={pinAction.pending}
                        onClick={() =>
                          void pinAction.run(
                            () => updateProposalPin(path, number, pin.input),
                            () => {
                              setStatus(`Updated pin ${pin.input}.`);
                              loadPins();
                            },
                          )
                        }
                      >
                        Update pin
                      </Button>
                    )}
                    {pin.proposal_number !== null && !pin.has_depends_on_link && editable && (
                      <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        disabled={pinAction.pending}
                        onClick={() => {
                          const targetRef = `${pin.project_path}#${pin.proposal_number}`;
                          void pinAction.run(
                            () => addProposalLink(path, number, targetRef, "depends_on"),
                            () => {
                              setStatus(`This depends on ${targetRef} now.`);
                              loadPins();
                            },
                          );
                        }}
                      >
                        Link dependency
                      </Button>
                    )}
                  </div>
                </div>
                {pin.warning && <p className="text-muted-foreground">{pin.warning}</p>}
                {pin.update_command && editable && (
                  <p className="text-muted-foreground">
                    Only changes that you sign can update it: run{" "}
                    <code className="font-mono wrap-anywhere text-foreground">{pin.update_command}</code> and push.
                  </p>
                )}
              </li>
            ))}
          </ul>
        </section>
      )}
      {groups.map(({ label, items, hidden }) => (
        <section key={label} aria-label={label} className="grid gap-1">
          <h3 className={cn(caption, "font-bold")}>{label}</h3>
          <ul className="grid gap-2">
            {items.map(({ link, own }) => (
              <LinkRow key={`${link.path}#${link.number}`} path={path} link={link}
                remove={editable && own ? {
                  run: () => removeProposalLink(path, number, `${link.path}#${link.number}`),
                  // The row and its focused button go away with the link.
                  done: () => {
                    setStatus(`Removed the link to ${proposalRef(path, link)}.`);
                    heading.current?.focus();
                  },
                } : null} />
            ))}
            {hidden && (
              <HiddenRow count={hidden.count} remove={editable ? {
                run: () => removeHiddenProposalLinks(path, number, hidden.kind),
                done: () => {
                  setStatus(hidden.count === 1 ? "Removed the link." : `Removed ${hidden.count} links.`);
                  heading.current?.focus();
                },
              } : null} />
            )}
          </ul>
        </section>
      ))}
      {editable && <AddLink path={path} number={number} onAdded={(to) => setStatus(`Linked ${to}.`)} />}
      <p role="status" className="sr-only">{status}</p>
    </Card>
  );
}

type Removal = { run: () => Promise<unknown>; done: () => void };

function RemoveButton({ label, remove }: { label: string; remove: Removal }) {
  const action = useAction({ toastErrors: true });
  return (
    <Button type="button" variant="ghost" size="icon-sm" className="-me-1 text-muted-foreground hover:text-foreground"
      aria-label={label} status={action.pending ? "loading" : "idle"}
      onClick={() => action.run(remove.run, remove.done)}>
      <HugeiconsIcon icon={XIcon} strokeWidth={2} />
    </Button>
  );
}

/** The links to `count` proposals that the viewer can't see, which can only be removed together. */
function HiddenRow({ count, remove }: { count: number; remove: Removal | null }) {
  return (
    <li className="flex min-w-0 items-start gap-1.5">
      <p className="min-w-0 flex-1 text-muted-foreground">{hiddenProposals(count)}</p>
      {remove && <RemoveButton label={count === 1 ? "Remove the link to a proposal in a private project" : `Remove the links to ${count} proposals in private projects`} remove={remove} />}
    </li>
  );
}

function LinkRow({ path, link, remove }: { path: string; link: ProposalLink; remove: Removal | null }) {
  const ref = proposalRef(path, link);
  const failed = link.checks === "failed" || link.checks === "timed_out" || link.checks === "error";
  return (
    <li className="flex min-w-0 items-start gap-1.5">
      <div className="grid min-w-0 flex-1 gap-0.5">
        <a className="focus-ring line-clamp-2 rounded-sm wrap-anywhere hover:underline" title={link.title}
          href={proposalHref(link.path, link.number)}>{link.title}</a>
        <p className={cn(caption, "flex flex-wrap items-center gap-x-1.5 gap-y-0.5")}>
          <span className="wrap-anywhere">{ref}</span>
          <RepoTag repo={repoOf(link.path)} />
          <Badge size="sm" tone={PROPOSAL_STATES[link.state].tone}>{PROPOSAL_STATES[link.state].label}</Badge>
          {link.checks
            ? <span className={cn(failed && "text-destructive")}>{CHECKS[link.checks]}</span>
            : isActiveState(link.state) && <span>No checks</span>}
        </p>
      </div>
      {remove && <RemoveButton label={`Remove the link to ${ref}`} remove={remove} />}
    </li>
  );
}

function AddLink({ path, number, onAdded }: { path: string; number: number; onAdded: (to: string) => void }) {
  const [kind, setKind] = React.useState<ProposalLinkKind>("depends_on");
  const [to, setTo] = React.useState("");
  const input = React.useRef<HTMLInputElement>(null);
  const action = useAction();
  const id = React.useId();
  const ref = to.trim();

  function add(event: React.SyntheticEvent) {
    event.preventDefault();
    if (!ref) {
      input.current?.focus();
      return;
    }
    void action.run(
      () => addProposalLink(path, number, ref, kind).catch((error: unknown) => {
        input.current?.focus();
        throw error;
      }),
      () => {
        setTo("");
        onAdded(ref);
      },
    );
  }

  return (
    <form className="grid gap-1.5" onSubmit={add}>
      <Label htmlFor={id}>Add a link</Label>
      <Select<ProposalLinkKind> value={kind} items={KINDS} onValueChange={(value) => { if (value) setKind(value); }}>
        <SelectTrigger aria-label="Kind of link" className="w-full"><SelectValue /></SelectTrigger>
        <SelectContent>
          {(Object.keys(KINDS) as ProposalLinkKind[]).map((option) => (
            <SelectItem key={option} value={option}>{KINDS[option]}</SelectItem>
          ))}
        </SelectContent>
      </Select>
      <div className="flex items-center gap-1.5">
        <Input ref={input} id={id} value={to} onChange={(event) => setTo(event.target.value)}
          placeholder="#41 or owner/name#41" autoComplete="off" autoCapitalize="none" autoCorrect="off" spellCheck={false}
          readOnly={action.pending} aria-invalid={action.error ? true : undefined}
          aria-describedby={action.error ? `${id}-error` : undefined} />
        <Button type="submit" variant="secondary" status={action.pending ? "loading" : "idle"}>Add</Button>
      </div>
      {action.error && <p id={`${id}-error`} role="alert" className="text-caption wrap-anywhere text-destructive">{action.error}</p>}
    </form>
  );
}
