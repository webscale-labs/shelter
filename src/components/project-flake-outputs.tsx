"use client";

import * as React from "react";
import { type FlakeEvaluation, type FlakeOutput, evaluateFlake, flakeEvaluation } from "$/ci_automation";
import { BuildLog } from "@/components/ci/build-log";
import { ClosureDiffView } from "@/components/ci/closure-diff";
import { errorMessage } from "@/components/problem";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { plural } from "@/lib/format";
import { SANDBOX_STATUS } from "@/lib/sandbox-status";

/** How often a queued or running evaluation is asked for its result again. */
const POLL_INTERVAL_MS = 3_000;

const changeTones = { added: "success", modified: "warning", removed: "danger" } as const;

/** The systems the outputs table shows first, in the design's order; others follow as found. */
const SYSTEM_ORDER = ["x86_64-linux", "aarch64-linux", "aarch64-darwin"];

const ACTIONS: Record<string, string> = {
  packages: "nix build",
  apps: "nix run",
  devShells: "nix develop",
};

/** The kind of an output, in the order its rows come in. */
const KIND_ORDER = ["packages", "apps", "devShells", "checks"];

type Row = {
  id: string;
  kind: string;
  name: string;
  /** The outputs of the row by system; empty for a kind the manifest gives no system. */
  bySystem: Map<string, FlakeOutput[]>;
  /** The row counts its outputs (checks) instead of listing one output each. */
  counted: boolean;
};

/** Groups the evaluation's outputs into table rows: one per output, or one per kind when counted. */
function rowsOf(outputs: FlakeOutput[]): Row[] {
  const rows = new Map<string, Row>();
  for (const output of outputs) {
    const counted = output.kind === "checks";
    const id = counted ? output.kind : `${output.kind}/${output.name}`;
    const row = rows.get(id) ?? {
      id,
      kind: output.kind,
      name: counted ? "" : output.name,
      bySystem: new Map(),
      counted,
    };
    const system = output.system ?? "";
    row.bySystem.set(system, [...(row.bySystem.get(system) ?? []), output]);
    rows.set(id, row);
  }
  const rank = (kind: string) => {
    const index = KIND_ORDER.indexOf(kind);
    return index === -1 ? KIND_ORDER.length : index;
  };
  return [...rows.values()].sort(
    (a, b) => rank(a.kind) - rank(b.kind) || a.name.localeCompare(b.name),
  );
}

/** The systems the table has a column for: those with output, the usual ones first. */
function systemsOf(outputs: FlakeOutput[]): string[] {
  const seen = new Set<string>();
  for (const output of outputs) if (output.system) seen.add(output.system);
  const known = SYSTEM_ORDER.filter((system) => seen.has(system));
  const rest = [...seen].filter((system) => !known.includes(system)).sort();
  return [...known, ...rest];
}

/** A cell's content: whether the output exists for the system, or its evaluation error. */
function Status({ outputs }: { outputs: FlakeOutput[] | undefined }) {
  const output = outputs?.[0];
  if (!output) return <span className="text-muted-foreground">—</span>;
  if (output.error !== null) {
    return (
      <span className="flex items-center gap-1.5" title={output.error}>
        <span className="font-bold text-destructive" aria-label={`Evaluation error: ${output.error}`}>
          ✕
        </span>
      </span>
    );
  }
  const identity = output.derivation ?? output.fingerprint;
  return (
    <span className="flex items-center gap-1.5" title={identity ?? `${output.kind}.${output.name}`}>
      <span className="font-bold text-success">✓</span>
    </span>
  );
}

/** How many of the kind the manifest has for the system (with error count if partial), or `—`. */
function Count({ row, system }: { row: Row; system: string }) {
  const items = row.bySystem.get(system) ?? [];
  if (items.length === 0) return <span className="text-muted-foreground">—</span>;
  const errored = items.filter((item) => item.error !== null);
  const ok = items.length - errored.length;
  if (errored.length === 0) {
    return <span className="font-bold text-foreground">{ok}</span>;
  }
  const title = errored.map((item) => `${item.name}: ${item.error}`).join("\n");
  return (
    <span className="inline-flex items-center gap-1 font-mono" title={title}>
      {ok > 0 && <span className="font-bold text-foreground">{ok}</span>}
      <span className="font-bold text-destructive">{errored.length}✕</span>
    </span>
  );
}

/** How many checks the manifest lists across every system. */
function checkCount(row: Row): number {
  return [...row.bySystem.values()].reduce((count, outputs) => count + outputs.length, 0);
}

/**
 * The evaluated outputs of the flake at the exact commit `commit`, as the page's Outputs table:
 * one row per output, one column per system the manifest names, and how to build it. The page
 * renders without it; this card asks for the evaluation on mount and polls while it is queued or
 * running, so reading the static parts of the flake never waits for Nix. Only x86_64-linux is
 * built, so a tick means the output evaluates, not that a build ran.
 *
 * Without `evaluate`, the revision has no flake, which the page says. The card then shows only for
 * a push that removed outputs, or for a job that is not done or failed.
 */
export function FlakeOutputs({
  path,
  commit,
  evaluate,
  staticDescription = null,
}: {
  path: string;
  commit: string;
  evaluate: boolean;
  staticDescription?: string | null;
}) {
  const [evaluation, setEvaluation] = React.useState<FlakeEvaluation | null>(null);
  const [absent, setAbsent] = React.useState(false);
  const [failure, setFailure] = React.useState<string | null>(null);
  const [attempt, setAttempt] = React.useState(0);

  React.useEffect(() => {
    let cancelled = false;
    let timer: number | undefined;
    const load = async () => {
      try {
        const result = evaluate ? await evaluateFlake(path, commit) : await flakeEvaluation(path, commit);
        if (cancelled) return;
        if (result === null) {
          setAbsent(true);
          return;
        }
        setEvaluation(result);
        setFailure(null);
        if (result.status === "queued" || result.status === "running") {
          timer = window.setTimeout(load, POLL_INTERVAL_MS);
        }
      } catch (error) {
        if (cancelled) return;
        setFailure(errorMessage(error));
      }
    };
    void load();
    return () => {
      cancelled = true;
      if (timer !== undefined) window.clearTimeout(timer);
    };
  }, [path, commit, evaluate, attempt]);

  if (absent) return null;

  const status = evaluation?.status;
  const pending = status === "queued" || status === "running";
  const failed = status === "failed" || status === "timed_out" || status === "error";
  const outputs = evaluation?.outputs ?? [];
  const erroredOutputs = outputs.filter((output) => output.error !== null);
  const rows = rowsOf(outputs);
  const systems = systemsOf(outputs);
  const caption = "text-caption text-muted-foreground";
  const removed = !evaluate && (evaluation?.changes?.length ?? 0) > 0;
  if (!evaluate && !pending && !failed && !removed) return null;

  return (
    <Card className="min-w-0 gap-0 overflow-clip p-0">
      <div className="flex min-w-0 flex-wrap items-center gap-2 px-3.5 py-2.5">
        <h2 className="text-label font-bold text-foreground">Outputs</h2>
        {status && !removed && (
          <Badge tone={SANDBOX_STATUS[status].tone} size="sm">
            {pending && <BadgeDot pulse />}
            {SANDBOX_STATUS[status].label}
          </Badge>
        )}
        {evaluation?.evalStatus === "partial" && (
          <Badge tone="warning" size="sm">
            partial · {erroredOutputs.length} {plural(erroredOutputs.length, "error")}
          </Badge>
        )}
        {evaluate && <span className={caption}>offline · x86_64-linux built</span>}
        {failure && (
          <Button
            type="button"
            size="sm"
            variant="ghost"
            className="ms-auto"
            onClick={() => {
              setFailure(null);
              setAttempt((value) => value + 1);
            }}
          >
            Try again
          </Button>
        )}
      </div>

      <div className="flex min-w-0 flex-col gap-2 px-3.5 pb-3">
        {staticDescription === null && evaluation?.description && (
          <p className="text-caption text-foreground">{evaluation.description}</p>
        )}
        {failure && (
          <p className="text-caption text-destructive">
            Could not evaluate the flake: {failure}
          </p>
        )}
        {!evaluation && !failure && <p className={caption}>Asking the server to evaluate this revision…</p>}
        {status === "disabled" && <p className={caption}>Flake evaluation is not enabled on this server.</p>}
        {status === "queued" && (
          <p className={caption}>The evaluation is queued. Its outputs appear here when it finishes.</p>
        )}
        {status === "running" && <p className={caption}>The sandbox job is running. This table updates itself.</p>}
        {status === "passed" && outputs.length === 0 && (
          <p className={caption}>
            {evaluate
              ? "The flake evaluates to no packages, checks, dev shells or apps."
              : "The flake was removed, and its outputs with it."}
          </p>
        )}

        {rows.length > 0 && (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead className="w-[300px] min-w-[180px] text-foreground">Output</TableHead>
                {systems.map((system) => (
                  <TableHead key={system} className="hidden font-mono text-foreground sm:table-cell">
                    {system}
                  </TableHead>
                ))}
                <TableHead className="w-[110px]" />
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((row) => (
                <TableRow key={row.id}>
                  <TableCell className="h-10">
                    <span className="flex flex-wrap items-center gap-1.5 font-mono font-bold text-foreground">
                      {row.counted ? "checks" : `${row.kind}.${row.name}`}
                      {row.kind === "packages" && row.name === "default" && (
                        <Badge tone="outline" size="sm" className="font-sans">
                          default
                        </Badge>
                      )}
                      {row.counted && (
                        <span className="font-sans font-normal text-caption text-muted-foreground">
                          {checkCount(row)} {plural(checkCount(row), "check")}
                        </span>
                      )}
                    </span>
                    {/* A phone has no system columns; each cell names its system instead. */}
                    <span className="mt-0.5 flex flex-wrap gap-x-2 gap-y-0.5 font-mono text-caption text-muted-foreground sm:hidden">
                      {systems.map((system) => {
                        const cell = row.bySystem.get(system);
                        if (!cell || cell.length === 0) return null;
                        const hasError = cell.some((item) => item.error !== null);
                        return (
                          <span key={system}>
                            <span className={hasError ? "text-destructive" : "text-success"}>
                              {hasError ? "✕" : "✓"}
                            </span>{" "}
                            {system}
                          </span>
                        );
                      })}
                    </span>
                  </TableCell>
                  {systems.map((system) => (
                    <TableCell key={system} className="hidden sm:table-cell">
                      {row.counted ? (
                        <Count row={row} system={system} />
                      ) : (
                        <Status outputs={row.bySystem.get(system)} />
                      )}
                    </TableCell>
                  ))}
                  <TableCell className="text-caption font-mono text-muted-foreground">
                    {ACTIONS[row.kind] ?? ""}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        )}

        {erroredOutputs.length > 0 && (
          <details open className="text-caption">
            <summary className="cursor-pointer font-medium text-destructive">
              Evaluation errors ({erroredOutputs.length})
            </summary>
            <ul className="mt-1.5 flex flex-col gap-1.5 rounded-md border border-destructive/30 bg-card-muted px-3 py-2">
              {erroredOutputs.map((output) => (
                <li
                  key={`${output.kind}/${output.system ?? ""}/${output.name}`}
                  className="flex min-w-0 flex-col gap-0.5"
                >
                  <span className="font-mono font-bold text-foreground">
                    {output.kind}
                    {output.system ? `.${output.system}` : ""}.{output.name}
                  </span>
                  <span className="font-mono text-[12px]/[18px] break-words text-destructive">
                    {output.error}
                  </span>
                </li>
              ))}
            </ul>
          </details>
        )}

        {evaluation && evaluation.changes !== null && (
          <details open={removed || undefined} className="text-caption">
            <summary className="cursor-pointer text-muted-foreground">
              Changed outputs{evaluation.changes.length > 0 ? ` (${evaluation.changes.length})` : ""}
            </summary>
            {evaluation.changes.length === 0 ? (
              <p className={`${caption} mt-1`}>This revision changes no evaluated outputs.</p>
            ) : (
              <ul className="mt-1 flex flex-col gap-1.5 font-mono">
                {evaluation.changes.map((change) => (
                  <li key={`${change.change}/${change.kind}/${change.system ?? ""}/${change.name}`} className="flex flex-col gap-1">
                    <span>
                      <Badge tone={changeTones[change.change]} size="sm">
                        {change.change}
                      </Badge>{" "}
                      {change.kind}
                      {change.system ? `.${change.system}` : ""}.{change.name}
                    </span>
                    {change.closureDiff && (
                      <div className="ps-2 font-sans">
                        <ClosureDiffView diff={change.closureDiff} />
                      </div>
                    )}
                  </li>
                ))}
              </ul>
            )}
          </details>
        )}

        {(evaluation?.log || evaluation?.graph) && (
          <details open={failed || undefined} className="text-caption">
            <summary className="cursor-pointer text-muted-foreground">Sandbox log</summary>
            <div className="mt-2">
              <BuildLog
                graph={evaluation.graph}
                log={evaluation.log ?? ""}
                downloadName={`flake-${commit.slice(0, 8)}.log`}
              />
            </div>
          </details>
        )}
        {failed && !evaluation?.log && <p className={caption}>The sandbox produced no log output.</p>}
      </div>
    </Card>
  );
}
