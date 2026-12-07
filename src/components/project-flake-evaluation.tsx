"use client";

import * as React from "react";
import { type FlakeEvaluation, flakeEvaluation } from "$/ci_automation";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";

/** How often a queued or running evaluation is asked for its result again. */
const POLL_INTERVAL_MS = 3_000;
const caption = "text-caption text-muted-foreground";

const statusLabels = {
  disabled: "Not enabled",
  queued: "Queued",
  running: "Running",
  passed: "Passed",
  failed: "Failed",
  timed_out: "Timed out",
  error: "Error",
} as const;

const statusTones = {
  disabled: "neutral",
  queued: "warning",
  running: "warning",
  passed: "success",
  failed: "danger",
  timed_out: "danger",
  error: "danger",
} as const;

const changeTones = { added: "success", modified: "warning", removed: "danger" } as const;

/**
 * The evaluated outputs of the flake at the exact commit `commit`, from the server's offline
 * evaluation slot. The page renders without it; this panel asks for the evaluation on mount and
 * keeps polling while it is queued or running, so reading the static parts of the flake never
 * waits for Nix. Only x86_64-linux is built; other systems are listed from the manifest.
 *
 * `descriptionKnown` says `flake.nix` states its description literally, so the page already shows
 * it; the evaluated description then adds nothing and is not repeated.
 */
export function FlakeEvaluationPanel({
  path,
  commit,
  descriptionKnown,
  evaluate,
}: {
  path: string;
  commit: string;
  descriptionKnown: boolean;
  evaluate: boolean;
}) {
  const shortCommit = commit.slice(0, 12);
  const [evaluation, setEvaluation] = React.useState<FlakeEvaluation | null>(null);
  const [absent, setAbsent] = React.useState(false);
  const [failure, setFailure] = React.useState<string | null>(null);
  const [attempt, setAttempt] = React.useState(0);

  React.useEffect(() => {
    let cancelled = false;
    let timer: number | undefined;
    // A result for an earlier revision must never show under this revision's commit.
    setEvaluation(null);
    setAbsent(false);
    setFailure(null);
    const load = async () => {
      try {
        const result = await flakeEvaluation(path, commit, evaluate);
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
        setFailure(error instanceof Error ? error.message : String(error));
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
  if (absent || (!evaluate && !evaluation && !failure)) return null;
  return (
    <Card className="min-w-0 gap-3 p-4">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="text-label font-bold text-foreground">Evaluated outputs</h2>
        {status && (
          <Badge tone={statusTones[status]} size="sm">
            {pending && <BadgeDot pulse />}
            {statusLabels[status]}
          </Badge>
        )}
        <span className={caption}>
          offline · x86_64-linux · <span className="font-mono">{shortCommit}</span>
        </span>
        {failure && (
          <Button
            type="button"
            size="sm"
            variant="ghost"
            className="ms-auto"
            onClick={() => setAttempt((value) => value + 1)}
          >
            Try again
          </Button>
        )}
      </div>

      {failure && (
        <Alert tone="danger">
          <AlertTitle>Could not evaluate the flake</AlertTitle>
          <AlertDescription>{failure}</AlertDescription>
        </Alert>
      )}
      {!evaluation && !failure && <p className={caption}>Asking the server to evaluate this revision…</p>}
      {status === "disabled" && <p className={caption}>Flake evaluation is not enabled on this server.</p>}
      {status === "queued" && (
        <p className={caption}>The evaluation is queued. Its outputs appear here when it finishes.</p>
      )}
      {status === "running" && (
        <p className={caption}>The sandbox job is running. This panel updates itself.</p>
      )}

      {!descriptionKnown && evaluation?.description && <p className="text-label">{evaluation.description}</p>}

      {evaluation && evaluation.outputs.length > 0 && <Outputs outputs={evaluation.outputs} />}

      {status === "passed" && evaluation && evaluation.outputs.length === 0 && (
        <p className={caption}>The flake evaluates to no packages, checks, dev shells or apps.</p>
      )}

      {evaluation && evaluation.changes !== null && <Changes changes={evaluation.changes} />}

      {evaluation?.log && (
        <details open={failed || undefined}>
          <summary className="cursor-pointer text-label font-bold text-foreground">Sandbox log</summary>
          <pre className="max-h-96 overflow-auto rounded-md border bg-card-muted px-3 py-2 font-mono text-[13px]/[20px] whitespace-pre-wrap break-words">
            {evaluation.log}
          </pre>
        </details>
      )}
      {failed && !evaluation?.log && <p className={caption}>The sandbox produced no log output.</p>}

      <p className={caption}>
        Locked public GitHub inputs are fetched separately. This sandbox evaluates the exact commit offline and
        builds only x86_64-linux outputs.
      </p>
    </Card>
  );
}

/** The flake's standard outputs, with derivation identities where available. */
function Outputs({ outputs }: { outputs: FlakeEvaluation["outputs"] }) {
  return (
    <Table>
      <TableHeader>
        <TableRow>
          <TableHead>Kind</TableHead>
          <TableHead className="hidden sm:table-cell">System</TableHead>
          <TableHead>Name</TableHead>
          <TableHead className="hidden sm:table-cell">Derivation</TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        {outputs.map((output) => (
          <TableRow key={`${output.kind}/${output.system ?? ""}/${output.name}`}>
            <TableCell className="align-top">
              <Badge tone="outline" size="sm">
                {output.kind}
              </Badge>
            </TableCell>
            <TableCell className="hidden align-top font-mono sm:table-cell">{output.system ?? "—"}</TableCell>
            <TableCell className="w-full align-top whitespace-normal sm:w-auto">
              <span className="font-mono break-all">{output.name}</span>
              {output.system && <span className="block text-caption text-muted-foreground sm:hidden">{output.system}</span>}
              {output.derivation && (
                <details className="mt-1 text-caption sm:hidden">
                  <summary className="cursor-pointer text-muted-foreground">Derivation</summary>
                  <code className="break-all">{output.derivation}</code>
                </details>
              )}
            </TableCell>
            <TableCell className="hidden align-top whitespace-normal sm:table-cell">
              {output.derivation === null ? (
                <span className="text-muted-foreground">—</span>
              ) : (
                <span className="font-mono text-caption break-all" title={output.derivation}>
                  {output.derivation}
                </span>
              )}
            </TableCell>
          </TableRow>
        ))}
      </TableBody>
    </Table>
  );
}

/** What this revision adds, modifies or removes from the outputs of the revision before it. */
function Changes({ changes }: { changes: NonNullable<FlakeEvaluation["changes"]> }) {
  if (changes.length === 0) {
    return <p className={caption}>This revision changes no evaluated outputs.</p>;
  }
  return (
    <>
      <h3 className="text-label font-bold text-foreground">Changed outputs</h3>
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>Change</TableHead>
            <TableHead>Kind</TableHead>
            <TableHead className="hidden sm:table-cell">System</TableHead>
            <TableHead>Name</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {changes.map((change) => (
            <TableRow key={`${change.change}/${change.kind}/${change.system ?? ""}/${change.name}`}>
              <TableCell className="align-top">
                <Badge tone={changeTones[change.change]} size="sm">
                  {change.change}
                </Badge>
              </TableCell>
              <TableCell className="align-top font-mono">{change.kind}</TableCell>
              <TableCell className="hidden align-top font-mono sm:table-cell">{change.system ?? "—"}</TableCell>
              <TableCell className="w-full align-top whitespace-normal sm:w-auto">
                <span className="font-mono break-all">{change.name}</span>
                {change.system && <span className="block text-caption text-muted-foreground sm:hidden">{change.system}</span>}
              </TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>
    </>
  );
}
