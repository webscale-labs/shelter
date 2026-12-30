"use client";

import * as React from "react";
import { type FlakeEvaluation, evaluateFlake, flakeEvaluation, runTrunkChecks } from "$/ci_evaluations";
import { type FlakeOutput } from "$/ci_manifest";
import { BuildLog } from "@/components/ci/build-log";
import { ClosureExplorer } from "@/components/ci/closure-explorer";
import { JobDebugControls } from "@/components/ci/job-debug-controls";
import { WrongHashes } from "@/components/ci/wrong-hashes";
import { OutputChanges } from "@/components/ci/output-changes";
import { useLoad, useTask } from "@/components/requests";
import { useOrigin } from "@/components/shell/clone";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { CopyTextButton } from "@/components/ui/copy-button";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { outputCommand, shellWord } from "@/lib/commands";
import { outputPath } from "@/lib/flake";
import { formatSeconds, formatSize, plural, shortId } from "@/lib/format";
import { flakeUrl, projectCacheHref } from "@/lib/project-route";
import { isFailed, isPending, SANDBOX_STATUS } from "@/lib/sandbox-status";
import { cn } from "@/lib/utils";

/** How often a queued or running evaluation is asked for its result again. */
const POLL_MS = 3_000;

const caption = "text-caption text-muted-foreground";

/** The systems the outputs table shows first; others follow as found. */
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
  /** Empty for the one row of all checks, which counts them. */
  name: string;
  /** The outputs of the row by system; `""` for a kind the manifest gives no system. */
  bySystem: Map<string, FlakeOutput[]>;
};

/** Table rows: one per output, but with `countChecks` a single one for all checks. */
function rowsOf(outputs: FlakeOutput[], countChecks: boolean): Row[] {
  const rows = new Map<string, Row>();
  for (const output of outputs) {
    const name = countChecks && output.kind === "checks" ? "" : output.name;
    const id = `${output.kind}/${name}`;
    const row = rows.get(id) ?? { id, kind: output.kind, name, bySystem: new Map() };
    const system = output.system ?? "";
    row.bySystem.set(system, [...(row.bySystem.get(system) ?? []), output]);
    rows.set(id, row);
  }
  const rank = (kind: string) => {
    const index = KIND_ORDER.indexOf(kind);
    return index === -1 ? KIND_ORDER.length : index;
  };
  return [...rows.values()].sort((a, b) => rank(a.kind) - rank(b.kind) || a.name.localeCompare(b.name));
}

/** The systems the table has a column for: those with output, the usual ones first. */
function systemsOf(outputs: FlakeOutput[]): string[] {
  const seen = new Set(outputs.flatMap((output) => output.system ?? []));
  const known = SYSTEM_ORDER.filter((system) => seen.has(system));
  return [...known, ...[...seen].filter((system) => !known.includes(system)).sort()];
}

/** A cell's content: whether the output exists for the system, cached size, or its evaluation error. */
function Status({ output, onInspect }: { output: FlakeOutput | undefined; onInspect?: (output: FlakeOutput) => void }) {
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

/** Copies the command that builds or runs the output of `row`. */
function CopyOutputAction({ row, path, commit, hasFlake }: {
  row: Row;
  path: string;
  commit: string;
  hasFlake: boolean;
}) {
  const origin = useOrigin();
  const action = ACTIONS[row.kind];
  if (!action) return null;

  const linux = row.bySystem.get("x86_64-linux")?.[0];
  const cached = hasFlake ? null : (linux?.cachedStorePath ?? null);
  let command: string | null = null;
  if (origin && hasFlake) {
    const system = linux ? "x86_64-linux" : ([...row.bySystem.keys()][0] ?? "x86_64-linux");
    command = outputCommand(flakeUrl(origin, path, commit), { kind: row.kind, system, name: row.name });
  } else if (origin && cached !== null) {
    command = `nix copy --from ${shellWord(`${origin}${projectCacheHref(path)}`)} ${shellWord(cached)}`;
  }
  if (!command) {
    const unnamed = origin !== null && hasFlake ? `${action} can’t be given this name` : undefined;
    return <span className="text-caption font-mono text-muted-foreground" title={unnamed}>{action}</span>;
  }

  return (
    <CopyTextButton
      value={command}
      title={`Copy: ${command}`}
      className="rounded border border-transparent px-1.5 py-0.5 font-mono text-caption text-muted-foreground hover:border-border hover:bg-card-muted hover:text-foreground"
    >
      {cached !== null ? "nix copy" : action}
    </CopyTextButton>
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

/**
 * The evaluated outputs of the flake at the exact commit `commit`: one row per output, one column per
 * system, and how to build it. The card asks for the evaluation itself, so that the rest of the page
 * never waits for Nix. Only x86_64-linux is built, so a tick means that the output evaluates, not
 * that a build ran.
 *
 * Without `evaluate`, the revision has no flake, which the page says. The card then shows only for
 * a push that removed outputs, or for a job that is not done or failed.
 */
export function FlakeOutputs({ path, commit, evaluate, hasFlake, staticDescription }: {
  path: string;
  commit: string;
  evaluate: boolean;
  hasFlake: boolean;
  staticDescription: string | null;
}) {
  const { data: evaluation, error: failure, reload } = useLoad(
    () => (evaluate ? evaluateFlake(path, commit) : flakeEvaluation(path, commit)),
    [path, commit, evaluate],
    { pollMs: (answer) => (isPending(answer?.status) ? POLL_MS : null) },
  );
  const checks = useTask();

  const status = evaluation?.status;
  const pending = isPending(status);
  const failed = isFailed(status);
  const outputs = evaluation?.outputs ?? [];
  const errored = outputs.filter((output) => output.error !== null);
  const uncached = outputs.filter((output) => output.cacheError !== null);
  const removed = !evaluate && (evaluation?.changes?.length ?? 0) > 0;
  if (evaluation === null || (!evaluate && !pending && !failed && !removed)) return null;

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
            partial · {errored.length} {plural(errored.length, "error")}
          </Badge>
        )}
        {evaluation && evaluation.systemRuns.length > 0 && (
          <div className="flex flex-wrap items-center gap-1.5">
            {evaluation.systemRuns.map((run) => (
              <React.Fragment key={run.system}>
                <Badge size="sm" tone={SANDBOX_STATUS[run.status].tone}>
                  {run.status === "running" && <BadgeDot pulse />}
                  <span className="font-mono">{run.system}</span>
                  {run.runnerName && <span className="opacity-80">· {run.runnerName}</span>}
                </Badge>
                <JobDebugControls projectPath={path} jobId={run.jobId} status={run.status} />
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
            disabled={checks.busy}
            title="Also adds packages that the binary cache lacks"
            onClick={() => void checks.run(async () => {
              await runTrunkChecks(path, commit);
              reload();
            })}
          >
            {checks.busy ? "Starting…" : "Run checks"}
          </Button>
        )}
        {failure && (
          <Button type="button" size="sm" variant="ghost" className="ms-auto" onClick={reload}>
            Try again
          </Button>
        )}
      </div>

      <div className="flex min-w-0 flex-col gap-2 px-3.5 pb-3">
        {evaluation && <WrongHashes projectPath={path} jobs={evaluation.systemRuns} />}
        {staticDescription === null && evaluation?.description && (
          <p className="text-caption text-foreground">{evaluation.description}</p>
        )}
        {checks.error && (
          <p className="text-caption text-destructive">Could not start the checks: {checks.error}</p>
        )}
        {failure && (
          <p className="text-caption text-destructive">
            Could not evaluate the flake: {failure}
          </p>
        )}
        {!evaluation && !failure && <p className={caption}>Asking the server to evaluate this revision…</p>}
        {status === "disabled" && <p className={caption}>{evaluation?.log ?? "Flake evaluation is not enabled on this server."}</p>}
        {status === "queued" && <p className={caption}>The evaluation is queued.</p>}
        {status === "running" && <p className={caption}>The evaluation is running.</p>}
        {evaluation?.outputHidden && <p className={caption}>{evaluation.log}</p>}
        {status === "passed" && !evaluation?.outputHidden && outputs.length === 0 && (
          <p className={caption}>
            {evaluate
              ? "The flake evaluates to no packages, checks, dev shells or apps."
              : "The flake was removed, and its outputs with it."}
          </p>
        )}

        {evaluation && outputs.length > 0 && (
          <OutputTable path={path} commit={commit} evaluation={evaluation} hasFlake={hasFlake} />
        )}

        {uncached.length > 0 && (
          <Messages
            title={`Not in the binary cache (${uncached.length})`}
            items={uncached.map((output) => ({ name: outputPath(output), text: output.cacheError }))}
          />
        )}
        {evaluation && evaluation.cacheFailures.length > 0 && (
          <Messages
            title="Adding to the binary cache failed"
            items={evaluation.cacheFailures.map(({ system, log }) => ({ name: system, text: log }))}
          />
        )}
        {errored.length > 0 && (
          <Messages
            title={`Evaluation errors (${errored.length})`}
            items={errored.map((output) => ({ name: outputPath(output), text: output.error }))}
            danger
          />
        )}

        {evaluation && evaluation.changes !== null && (
          <details open={removed || undefined} className="text-caption">
            <summary className="cursor-pointer text-muted-foreground">
              Changed outputs{evaluation.changes.length > 0 ? ` (${evaluation.changes.length})` : ""}
            </summary>
            <div className="mt-1">
              {evaluation.changes.length === 0 ? (
                <p className={caption}>This revision changes no evaluated outputs.</p>
              ) : (
                <OutputChanges changes={evaluation.changes} />
              )}
            </div>
          </details>
        )}

        {evaluation && status !== "disabled" && !evaluation.outputHidden && (evaluation.log || evaluation.graph) && (
          <details open={failed || undefined} className="text-caption">
            <summary className="cursor-pointer text-muted-foreground">Sandbox log</summary>
            <div className="mt-2">
              <BuildLog
                graph={evaluation.graph}
                log={evaluation.log ?? ""}
                status={evaluation.status}
                downloadName={`flake-${shortId(commit)}.log`}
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

function OutputTable({ path, commit, evaluation, hasFlake }: {
  path: string;
  commit: string;
  evaluation: FlakeEvaluation;
  hasFlake: boolean;
}) {
  const [inspected, setInspected] = React.useState<FlakeOutput | null>(null);
  const [checksOpen, setChecksOpen] = React.useState(false);
  const { outputs, graph } = evaluation;
  const systems = systemsOf(outputs);
  const inspect = (output: FlakeOutput) =>
    setInspected((shown) => (shown && outputPath(shown) === outputPath(output) ? null : output));

  return (
    <>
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
          {rowsOf(outputs, true).map((row) => {
            const { kind, name, bySystem } = row;
            const all = [...bySystem.values()].flat();
            const anySystem = bySystem.get("");
            return (
              <React.Fragment key={row.id}>
                <TableRow>
                  <TableCell className="h-10 wrap-anywhere whitespace-normal max-sm:py-1.5">
                    <span className="flex flex-wrap items-center gap-1.5 font-mono font-bold text-foreground">
                      {kind === "checks" ? (
                        <button
                          type="button"
                          onClick={() => setChecksOpen((open) => !open)}
                          className="inline-flex items-center gap-1.5 text-start hover:underline"
                          aria-expanded={checksOpen}
                        >
                          <span aria-hidden className={caption}>
                            {checksOpen ? "▾" : "▸"}
                          </span>
                          checks
                          <span className="font-sans font-normal text-caption text-muted-foreground">
                            {all.length} {plural(all.length, "check")}
                          </span>
                        </button>
                      ) : (
                        `${kind}.${name}`
                      )}
                      {kind === "packages" && name === "default" && (
                        <Badge tone="outline" size="sm" className="font-sans">
                          default
                        </Badge>
                      )}
                      {(kind === "devShells" || kind === "packages") && all.some((output) => output.cachedStorePath !== null) && (
                        <Badge tone="success" size="sm" className="font-sans">
                          cached
                        </Badge>
                      )}
                    </span>
                    {/* A phone has no system columns; each cell names its system instead. */}
                    <span className="mt-0.5 flex flex-wrap gap-x-2 gap-y-0.5 font-mono text-caption text-muted-foreground sm:hidden">
                      {systems.map((system) => {
                        const cell = bySystem.get(system);
                        if (!cell) return null;
                        const hasError = cell.some((output) => output.error !== null);
                        return (
                          <span key={system}>
                            <span className={hasError ? "text-destructive" : "text-success"}>
                              {hasError ? "✕" : "✓"}
                            </span>{" "}
                            {system}
                          </span>
                        );
                      })}
                      {anySystem && (
                        <span>
                          <span className="text-success">✓</span> any system
                        </span>
                      )}
                    </span>
                  </TableCell>
                  {anySystem && systems.length > 0 ? (
                    <TableCell colSpan={systems.length} className="hidden text-caption text-muted-foreground sm:table-cell">
                      <span className="inline-flex items-center gap-1.5">
                        <span className="font-bold text-success">✓</span>
                        <span className="truncate">
                          {(kind === "templates" && anySystem[0]?.fingerprint) || "any system"}
                        </span>
                      </span>
                    </TableCell>
                  ) : (
                    systems.map((system) => (
                      <TableCell key={system} className="hidden sm:table-cell">
                        {kind === "checks" ? (
                          <Count row={row} system={system} />
                        ) : (
                          <Status output={bySystem.get(system)?.[0]} onInspect={inspect} />
                        )}
                      </TableCell>
                    ))
                  )}
                  <TableCell className="text-end">
                    {kind !== "checks" && <CopyOutputAction row={row} path={path} commit={commit} hasFlake={hasFlake} />}
                  </TableCell>
                </TableRow>
                {kind === "checks" && checksOpen && rowsOf(all, false).map((check) => {
                  const derivation = check.bySystem.get("x86_64-linux")?.[0]?.derivation ?? null;
                  const built = graph?.nodes.filter((node) => node.drvPath === derivation && node.elapsedMs !== null).at(-1);
                  const elapsed = derivation === null ? null : (built?.elapsedMs ?? null);
                  return (
                    <TableRow key={check.id} className="bg-card-muted/50">
                      <TableCell className="h-9 ps-7">
                        <span className="flex flex-wrap items-center gap-1.5 font-mono text-caption text-foreground">
                          {check.name}
                          {elapsed !== null && (
                            <span className="text-[11px] text-muted-foreground">
                              · {formatSeconds(elapsed)}
                            </span>
                          )}
                        </span>
                      </TableCell>
                      {systems.map((system) => (
                        <TableCell key={system} className="hidden sm:table-cell">
                          <Status output={check.bySystem.get(system)?.[0]} />
                        </TableCell>
                      ))}
                      <TableCell className="text-end">
                        <CopyOutputAction row={check} path={path} commit={commit} hasFlake={hasFlake} />
                      </TableCell>
                    </TableRow>
                  );
                })}
              </React.Fragment>
            );
          })}
        </TableBody>
      </Table>

      {inspected && inspected.system && (
        <ClosureExplorer
          key={outputPath(inspected)}
          path={path}
          commit={commit}
          kind={inspected.kind}
          attr={inspected.name}
          system={inspected.system}
          storePath={inspected.cachedStorePath}
          onClose={() => setInspected(null)}
        />
      )}
    </>
  );
}

/** What went wrong with each of `items`, folded unless it is `danger`. */
function Messages({ title, items, danger = false }: {
  title: string;
  items: { name: string; text: string | null }[];
  danger?: boolean;
}) {
  return (
    <details open={danger || undefined} className="text-caption">
      <summary className={cn("cursor-pointer", danger ? "font-medium text-destructive" : "text-muted-foreground")}>
        {title}
      </summary>
      <ul className={cn("mt-1.5 flex flex-col gap-1.5 rounded-md border bg-card-muted px-3 py-2", danger && "border-destructive/30")}>
        {items.map(({ name, text }) => (
          <li key={name} className="flex min-w-0 flex-col gap-0.5">
            <span className="font-mono font-bold text-foreground">{name}</span>
            <span className={cn("font-mono text-[12px]/[18px] break-words whitespace-pre-wrap", danger ? "text-destructive" : "text-muted-foreground")}>
              {text}
            </span>
          </li>
        ))}
      </ul>
    </details>
  );
}
