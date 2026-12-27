"use client";

import * as React from "react";
import { type FlakeEvaluation, type FlakeOutput, evaluateFlake, flakeEvaluation, runTrunkChecks } from "$/ci_automation";
import { BuildLog } from "@/components/ci/build-log";
import { ClosureDiffView } from "@/components/ci/closure-diff";
import { ClosureExplorer } from "@/components/ci/closure-explorer";
import { DrvDiffView } from "@/components/ci/drv-diff";
import { JobDebugControls } from "@/components/ci/job-debug-controls";
import { useOrigin } from "@/components/shell/clone";
import { errorMessage } from "@/components/problem";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { outputCommand, shellWord } from "@/lib/commands";
import { formatSeconds, formatSize, plural } from "@/lib/format";
import { flakeUrl, projectCacheHref } from "@/lib/project-route";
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
  nixosConfigurations: "nixos-rebuild",
  homeConfigurations: "home-manager",
  "deploy.nodes": "deploy",
  templates: "nix flake init",
  checks: "nix build",
};

/** The kind of an output, in the order its rows come in. */
const KIND_ORDER = [
  "packages",
  "apps",
  "devShells",
  "nixosConfigurations",
  "homeConfigurations",
  "deploy.nodes",
  "templates",
  "nixosModules",
  "homeManagerModules",
  "darwinModules",
  "overlays",
  "checks",
];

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

/** A cell's content: whether the output exists for the system, cached size, or its evaluation error. */
function Status({
  outputs,
  onInspect,
}: {
  outputs: FlakeOutput[] | undefined;
  onInspect?: (output: FlakeOutput) => void;
}) {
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
  const identity = output.cachedStorePath ?? output.derivation ?? output.fingerprint;
  const cachedSize = output.closureSize ?? output.cachedNarSize;
  return (
    <span className="flex flex-wrap items-center gap-1.5" title={identity ?? `${output.kind}.${output.name}`}>
      <span className="font-bold text-success">✓</span>
      {output.cachedStorePath !== null && cachedSize !== null && onInspect && (
        <button
          type="button"
          onClick={() => onInspect(output)}
          className="rounded border border-border bg-card-muted px-1.5 py-0.5 font-mono text-[11px]/[14px] text-muted-foreground hover:border-foreground hover:text-foreground"
          title={
            output.closurePaths !== null
              ? `Inspect runtime closure (${output.closurePaths} paths, ${formatSize(cachedSize)})`
              : `Cached in binary cache (${formatSize(cachedSize)})`
          }
        >
          {output.kind === "devShells" ? `cached · ${formatSize(cachedSize)}` : formatSize(cachedSize)}
        </button>
      )}
    </span>
  );
}

function CopyOutputAction({
  row,
  path,
  commit,
  hasFlake,
}: {
  row: Row;
  path: string;
  commit: string;
  hasFlake: boolean;
}) {
  const origin = useOrigin();
  const [copied, setCopied] = React.useState(false);
  const action = ACTIONS[row.kind];
  if (!action) return null;

  const cachedLinux = row.bySystem.get("x86_64-linux")?.[0];
  const command = (() => {
    if (!origin) return null;
    if (hasFlake) {
      const system = cachedLinux ? "x86_64-linux" : ([...row.bySystem.keys()][0] ?? "x86_64-linux");
      return outputCommand(flakeUrl(origin, path, commit), { kind: row.kind, system, name: row.name });
    }
    if (cachedLinux?.cachedStorePath) {
      return `nix copy --from ${shellWord(`${origin}${projectCacheHref(path)}`)} ${shellWord(cachedLinux.cachedStorePath)}`;
    }
    return null;
  })();

  const label = !hasFlake && cachedLinux?.cachedStorePath ? "nix copy" : action;
  if (!command) {
    const unnamed = origin !== null && hasFlake ? `${label} can’t be given this name` : undefined;
    return <span className="text-caption font-mono text-muted-foreground" title={unnamed}>{action}</span>;
  }

  return (
    <button
      type="button"
      onClick={() => {
        void navigator.clipboard.writeText(command).then(() => {
          setCopied(true);
          window.setTimeout(() => setCopied(false), 1600);
        });
      }}
      title={`Copy: ${command}`}
      className="rounded border border-transparent px-1.5 py-0.5 font-mono text-caption text-muted-foreground hover:border-border hover:bg-card-muted hover:text-foreground"
    >
      {copied ? "copied ✓" : label}
    </button>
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
  hasFlake = true,
  staticDescription = null,
}: {
  path: string;
  commit: string;
  evaluate: boolean;
  hasFlake?: boolean;
  staticDescription?: string | null;
}) {
  const [evaluation, setEvaluation] = React.useState<FlakeEvaluation | null>(null);
  const [absent, setAbsent] = React.useState(false);
  const [failure, setFailure] = React.useState<string | null>(null);
  const [attempt, setAttempt] = React.useState(0);
  const [starting, setStarting] = React.useState(false);
  const [startFailure, setStartFailure] = React.useState<string | null>(null);
  const [inspected, setInspected] = React.useState<FlakeOutput | null>(null);
  const [checksOpen, setChecksOpen] = React.useState(false);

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

  const status = evaluation?.status;
  const pending = status === "queued" || status === "running";
  const failed = status === "failed" || status === "timed_out" || status === "error";
  const outputs = React.useMemo(() => evaluation?.outputs ?? [], [evaluation]);
  const uncachedOutputs = outputs.filter((output) => output.cacheError !== null);
  const erroredOutputs = outputs.filter((output) => output.error !== null);
  const rows = rowsOf(outputs);
  const systems = systemsOf(outputs);
  const drvDurations = React.useMemo(() => {
    const map = new Map<string, number>();
    for (const node of evaluation?.graph?.nodes ?? []) {
      if (node.drvPath && node.elapsedMs !== null) {
        map.set(node.drvPath, node.elapsedMs);
      }
    }
    return map;
  }, [evaluation?.graph]);
  const checkDetailRows = React.useMemo(() => {
    const map = new Map<string, Row>();
    for (const output of outputs) {
      if (output.kind !== "checks") continue;
      const id = `checks/${output.name}`;
      const row = map.get(id) ?? {
        id,
        kind: "checks",
        name: output.name,
        bySystem: new Map(),
        counted: false,
      };
      const sys = output.system ?? "";
      row.bySystem.set(sys, [...(row.bySystem.get(sys) ?? []), output]);
      map.set(id, row);
    }
    return [...map.values()].sort((a, b) => a.name.localeCompare(b.name));
  }, [outputs]);
  const caption = "text-caption text-muted-foreground";
  const removed = !evaluate && (evaluation?.changes?.length ?? 0) > 0;
  if (absent || (!evaluate && !pending && !failed && !removed)) return null;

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
        {evaluation && evaluation.systemRuns.length > 0 && (
          <div className="flex flex-wrap items-center gap-1.5">
            {evaluation.systemRuns.map((sr) => (
              <React.Fragment key={sr.system}>
                <Badge size="sm" tone={SANDBOX_STATUS[sr.status].tone}>
                  {sr.status === "running" && <BadgeDot pulse />}
                  <span className="font-mono">{sr.system}</span>
                  {sr.runnerName && <span className="opacity-80">· {sr.runnerName}</span>}
                </Badge>
                <JobDebugControls projectPath={path} jobId={sr.jobId} status={sr.status} />
              </React.Fragment>
            ))}
          </div>
        )}
        {evaluation?.canRunChecks && !failure && (
          <Button
            type="button"
            size="sm"
            variant="ghost"
            className="ms-auto"
            disabled={starting}
            title="Also adds packages that the binary cache lacks"
            onClick={() => {
              setStarting(true);
              setStartFailure(null);
              runTrunkChecks(path, commit)
                .then(
                  () => setAttempt((value) => value + 1),
                  (error: unknown) => setStartFailure(errorMessage(error)),
                )
                .finally(() => setStarting(false));
            }}
          >
            {starting ? "Starting…" : "Run checks"}
          </Button>
        )}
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
        {startFailure && (
          <p className="text-caption text-destructive">Could not start the checks: {startFailure}</p>
        )}
        {failure && (
          <p className="text-caption text-destructive">
            Could not evaluate the flake: {failure}
          </p>
        )}
        {!evaluation && !failure && <p className={caption}>Asking the server to evaluate this revision…</p>}
        {status === "disabled" && <p className={caption}>{evaluation?.log ?? "Flake evaluation is not enabled on this server."}</p>}
        {status === "queued" && (
          <p className={caption}>The evaluation is queued.</p>
        )}
        {status === "running" && <p className={caption}>The evaluation is running.</p>}
        {evaluation?.outputHidden && <p className={caption}>{evaluation.log}</p>}
        {status === "passed" && !evaluation?.outputHidden && outputs.length === 0 && (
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
                <React.Fragment key={row.id}>
                  <TableRow>
                    <TableCell className="h-10 wrap-anywhere whitespace-normal max-sm:py-1.5">
                      <span className="flex flex-wrap items-center gap-1.5 font-mono font-bold text-foreground">
                        {row.counted ? (
                          <button
                            type="button"
                            onClick={() => setChecksOpen((prev) => !prev)}
                            className="inline-flex items-center gap-1.5 text-start hover:underline"
                            aria-expanded={checksOpen}
                          >
                            <span aria-hidden className="text-caption text-muted-foreground">
                              {checksOpen ? "▾" : "▸"}
                            </span>
                            checks
                            <span className="font-sans font-normal text-caption text-muted-foreground">
                              {checkCount(row)} {plural(checkCount(row), "check")}
                            </span>
                          </button>
                        ) : (
                          `${row.kind}.${row.name}`
                        )}
                        {row.kind === "packages" && row.name === "default" && (
                          <Badge tone="outline" size="sm" className="font-sans">
                            default
                          </Badge>
                        )}
                        {(row.kind === "devShells" || row.kind === "packages") &&
                          [...row.bySystem.values()].some((list) =>
                            list.some((item) => item.cachedStorePath !== null),
                          ) && (
                            <Badge tone="success" size="sm" className="font-sans">
                              cached
                            </Badge>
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
                        {row.bySystem.has("") && (
                          <span>
                            <span className="text-success">✓</span> any system
                          </span>
                        )}
                      </span>
                    </TableCell>
                    {row.bySystem.has("") && systems.length > 0 ? (
                      <TableCell colSpan={systems.length} className="hidden text-caption text-muted-foreground sm:table-cell">
                        <span className="inline-flex items-center gap-1.5">
                          <span className="font-bold text-success">✓</span>
                          <span className="truncate">
                            {row.kind === "templates" && row.bySystem.get("")?.[0]?.fingerprint
                              ? row.bySystem.get("")![0]!.fingerprint
                              : "any system"}
                          </span>
                        </span>
                      </TableCell>
                    ) : (
                      systems.map((system) => (
                        <TableCell key={system} className="hidden sm:table-cell">
                          {row.counted ? (
                            <Count row={row} system={system} />
                          ) : (
                            <Status
                              outputs={row.bySystem.get(system)}
                              onInspect={(output) =>
                                setInspected((cur) =>
                                  cur?.kind === output.kind && cur.name === output.name && cur.system === output.system
                                    ? null
                                    : output,
                                )
                              }
                            />
                          )}
                        </TableCell>
                      ))
                    )}
                    <TableCell className="text-end">
                      {!row.counted && (
                        <CopyOutputAction row={row} path={path} commit={commit} hasFlake={hasFlake} />
                      )}
                    </TableCell>
                  </TableRow>
                  {row.counted &&
                    checksOpen &&
                    checkDetailRows.map((checkRow) => {
                      const linuxDrv = checkRow.bySystem.get("x86_64-linux")?.[0]?.derivation ?? null;
                      const elapsed = linuxDrv ? (drvDurations.get(linuxDrv) ?? null) : null;
                      return (
                        <TableRow key={checkRow.id} className="bg-card-muted/50">
                          <TableCell className="h-9 ps-7">
                            <span className="flex flex-wrap items-center gap-1.5 font-mono text-caption text-foreground">
                              {checkRow.name}
                              {elapsed !== null && (
                                <span className="text-[11px] text-muted-foreground">
                                  · {formatSeconds(elapsed)}
                                </span>
                              )}
                            </span>
                          </TableCell>
                          {systems.map((system) => (
                            <TableCell key={system} className="hidden sm:table-cell">
                              <Status outputs={checkRow.bySystem.get(system)} />
                            </TableCell>
                          ))}
                          <TableCell className="text-end">
                            <CopyOutputAction row={checkRow} path={path} commit={commit} hasFlake={hasFlake} />
                          </TableCell>
                        </TableRow>
                      );
                    })}
                </React.Fragment>
              ))}
            </TableBody>
          </Table>
        )}

        {inspected && inspected.system && (
          <ClosureExplorer
            key={`${inspected.kind}/${inspected.system}/${inspected.name}`}
            path={path}
            commit={commit}
            kind={inspected.kind}
            attr={inspected.name}
            system={inspected.system}
            storePath={inspected.cachedStorePath}
            onClose={() => setInspected(null)}
          />
        )}

        {uncachedOutputs.length > 0 && (
          <details className="text-caption">
            <summary className="cursor-pointer text-muted-foreground">
              Not in the binary cache ({uncachedOutputs.length})
            </summary>
            <ul className="mt-1.5 flex flex-col gap-1.5 rounded-md border bg-card-muted px-3 py-2">
              {uncachedOutputs.map((output) => (
                <li
                  key={`${output.kind}/${output.system ?? ""}/${output.name}`}
                  className="flex min-w-0 flex-col gap-0.5"
                >
                  <span className="font-mono font-bold text-foreground">
                    {output.kind}
                    {output.system ? `.${output.system}` : ""}.{output.name}
                  </span>
                  <span className="font-mono text-[12px]/[18px] break-words whitespace-pre-wrap text-muted-foreground">
                    {output.cacheError}
                  </span>
                </li>
              ))}
            </ul>
          </details>
        )}

        {evaluation !== null && evaluation.cacheFailures.length > 0 && (
          <details className="text-caption">
            <summary className="cursor-pointer text-muted-foreground">Adding to the binary cache failed</summary>
            <ul className="mt-1.5 flex flex-col gap-1.5 rounded-md border bg-card-muted px-3 py-2">
              {evaluation.cacheFailures.map((failure) => (
                <li key={failure.system} className="flex min-w-0 flex-col gap-0.5">
                  <span className="font-mono font-bold text-foreground">{failure.system}</span>
                  <span className="font-mono text-[12px]/[18px] break-words whitespace-pre-wrap text-muted-foreground">
                    {failure.log}
                  </span>
                </li>
              ))}
            </ul>
          </details>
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
                    {change.drvDiff && (
                      <div className="ps-2 font-sans">
                        <DrvDiffView diff={change.drvDiff} />
                      </div>
                    )}
                    {change.drvDiffNote && (
                      <p className="ps-2 font-sans text-muted-foreground">{change.drvDiffNote}</p>
                    )}
                  </li>
                ))}
              </ul>
            )}
          </details>
        )}

        {evaluation && status !== "disabled" && !evaluation.outputHidden && (evaluation.log || evaluation.graph) && (
          <details open={failed || undefined} className="text-caption">
            <summary className="cursor-pointer text-muted-foreground">Sandbox log</summary>
            <div className="mt-2">
              <BuildLog
                graph={evaluation.graph}
                log={evaluation.log ?? ""}
                downloadName={`flake-${commit.slice(0, 8)}.log`}
                projectPath={path}
                commit={commit}
              />
            </div>
          </details>
        )}
        {failed && !evaluation?.log && <p className={caption}>The sandbox produced no log output.</p>}
      </div>
    </Card>
  );
}
