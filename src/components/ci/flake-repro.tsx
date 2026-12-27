"use client";

import * as React from "react";
import {
  type ProjectReproducibilityView,
  projectReproducibility,
  type ReproDiffFile,
  type ReproOutputView,
  type ReproResultView,
} from "$/ci_repro";
import { errorMessage } from "@/components/problem";
import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Card } from "@/components/ui/card";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { formatSize, plural, shortId } from "@/lib/format";
import { changeHref } from "@/lib/project-route";

type Tone = "success" | "warning" | "danger" | "neutral";

function reproTone(status: string): Tone {
  switch (status) {
    case "reproducible":
      return "success";
    case "differs":
      return "warning";
    case "failed":
      return "danger";
    default:
      return "neutral";
  }
}

const CHANGE_TONES: Record<string, Tone> = { added: "success", removed: "danger", modified: "warning" };

/** The worst result of all: a rebuild that failed proves nothing about its output. */
function worstTone(results: ReproResultView[]): Tone {
  const tones = results.map((result) => reproTone(result.status));
  return (["danger", "warning", "neutral"] as const).find((tone) => tones.includes(tone)) ?? "success";
}

/**
 * Reproducibility dashboard card on the Flake page: whether each trunk output was the same when it was
 * built again, with the files that differ and both NARs while they are kept.
 */
export function FlakeReproducibilityCard({ path }: { path: string }) {
  const [view, setView] = React.useState<ProjectReproducibilityView | null>(null);
  const [error, setError] = React.useState<string | null>(null);

  React.useEffect(() => {
    let active = true;
    projectReproducibility(path).then(
      (data) => {
        if (!active) return;
        setView(data);
        setError(null);
      },
      (err: unknown) => {
        if (active) setError(errorMessage(err));
      },
    );
    return () => {
      active = false;
    };
  }, [path]);

  if (error !== null) {
    return (
      <Alert tone="danger">
        <AlertTitle>Could not load the reproducibility checks</AlertTitle>
        <AlertDescription>{error}</AlertDescription>
      </Alert>
    );
  }
  if (!view || (!view.enabled && view.results.length === 0)) return null;

  const reproducibleCount = view.results.filter((r) => r.status === "reproducible").length;

  return (
    <Card className="min-w-0 gap-3">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="text-label font-bold text-foreground">Reproducibility</h2>
        {view.results.length > 0 && (
          <Badge tone={worstTone(view.results)} size="sm">
            {reproducibleCount}/{view.results.length} bit-for-bit reproducible
          </Badge>
        )}
        <span className="ms-auto text-caption text-muted-foreground">
          {view.enabled && view.nextRunAt ? (
            <Time value={view.nextRunAt} prefix="Next check" />
          ) : view.enabled ? (
            `Scheduled (${view.outputsSelector})`
          ) : (
            "Schedule paused"
          )}
        </span>
      </div>

      {view.results.length === 0 ? (
        <p className="text-caption text-muted-foreground">
          Scheduled for <span className="font-mono">{view.outputsSelector}</span>; waiting for the first rebuild run.
        </p>
      ) : (
        <ul className="divide-y divide-border">
          {view.results.map((item) => (
            <ReproResult key={item.id} path={path} item={item} />
          ))}
        </ul>
      )}
    </Card>
  );
}

function ReproResult({ path, item }: { path: string; item: ReproResultView }) {
  // A single output that is the same says nothing that the badge doesn't.
  const showOutputs = item.outputs.length > 1 || item.outputs.some((output) => !output.reproducible);
  return (
    <li className="flex flex-col gap-2 py-2 first:pt-0 last:pb-0">
      <div className="flex flex-wrap items-center gap-2 text-caption">
        <Badge tone={reproTone(item.status)} size="sm">
          {item.status}
        </Badge>
        <span className="font-mono font-semibold break-all text-foreground">
          {item.outputKind === "packages" ? item.outputName : `${item.outputKind}.${item.outputName}`}
        </span>
        <span className="text-muted-foreground">{item.system}</span>
        <a
          href={changeHref(path, item.commitId)}
          className="font-mono text-accent hover:text-accent-hover hover:underline"
        >
          {shortId(item.commitId)}
        </a>
        <span className="ms-auto text-muted-foreground">
          <Time value={item.checkedAt} />
        </span>
      </div>

      {item.outputHidden !== null && <p className="text-caption text-muted-foreground">{item.outputHidden}</p>}

      {showOutputs && (
        <ul className="flex flex-col gap-1 text-caption">
          {item.outputs.map((output) => (
            <ReproOutputRow key={output.name} output={output} />
          ))}
        </ul>
      )}

      {item.diffFiles.length > 0 && (
        <details className="text-caption">
          <summary className="cursor-pointer font-medium text-foreground">
            {item.diffTruncated ? "More than " : ""}
            {item.diffFiles.length} differing {plural(item.diffFiles.length, "file")}
          </summary>
          <DiffTable files={item.diffFiles} />
        </details>
      )}

      {item.log !== null && item.log.length > 0 && (
        <details className="text-caption">
          <summary className="cursor-pointer font-medium text-foreground">Why the rebuild failed</summary>
          <pre className="mt-1.5 max-h-72 overflow-auto rounded-md border bg-card-muted px-3 py-2 font-mono text-[12px]/[18px] whitespace-pre-wrap break-words">
            {item.log}
          </pre>
        </details>
      )}
    </li>
  );
}

function ReproOutputRow({ output }: { output: ReproOutputView }) {
  const link = "text-accent hover:text-accent-hover hover:underline";
  return (
    <li className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5">
      <Badge tone={output.reproducible ? "success" : "warning"} size="sm">
        {output.reproducible ? "same" : "differs"}
      </Badge>
      <span className="font-mono text-foreground">{output.name}</span>
      <span className="min-w-0 font-mono break-all text-muted-foreground">{output.storePath}</span>
      {output.originalNarUrl !== null && (
        <a href={output.originalNarUrl} download className={link}>
          Original NAR
        </a>
      )}
      {output.rebuiltNarUrl !== null && (
        <a href={output.rebuiltNarUrl} download className={link}>
          Rebuilt NAR
        </a>
      )}
    </li>
  );
}

function DiffTable({ files }: { files: ReproDiffFile[] }) {
  return (
    <div className="mt-1.5 max-h-96 overflow-auto">
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>Change</TableHead>
            <TableHead>Path</TableHead>
            <TableHead>Original</TableHead>
            <TableHead>Rebuilt</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {files.map((file) => (
            <TableRow key={file.path}>
              <TableCell>
                <Badge size="sm" tone={CHANGE_TONES[file.kind] ?? "neutral"}>
                  {file.kind}
                </Badge>
              </TableCell>
              <TableCell className="font-mono break-all">{file.path}</TableCell>
              <TableCell className="tabular-nums text-muted-foreground">
                {file.originalSize !== null ? formatSize(file.originalSize) : "—"}
              </TableCell>
              <TableCell className="tabular-nums text-muted-foreground">
                {file.checkSize !== null ? formatSize(file.checkSize) : "—"}
              </TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>
    </div>
  );
}
