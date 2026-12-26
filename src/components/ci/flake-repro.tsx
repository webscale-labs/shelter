"use client";

import * as React from "react";
import { type ProjectReproducibilityView, projectReproducibility } from "$/ci_repro";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Card } from "@/components/ui/card";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { formatSize, shortId } from "@/lib/format";
import { changeHref } from "@/lib/project-route";

function reproTone(status: string): "success" | "warning" | "danger" | "neutral" {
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

/**
 * Reproducibility dashboard card on the Flake page: shows bit-for-bit rebuild status per trunk
 * output and an expandable file-level NAR diff viewer whenever a rebuild differs.
 */
export function FlakeReproducibilityCard({ path }: { path: string }) {
  const [view, setView] = React.useState<ProjectReproducibilityView | null>(null);

  React.useEffect(() => {
    let active = true;
    projectReproducibility(path).then(
      (data) => {
        if (active) setView(data);
      },
      () => {
        if (active) setView(null);
      },
    );
    return () => {
      active = false;
    };
  }, [path]);

  if (!view || (!view.enabled && view.results.length === 0)) return null;

  const reproducibleCount = view.results.filter((r) => r.status === "reproducible").length;
  const diffCount = view.results.filter((r) => r.status === "differs").length;

  return (
    <Card className="min-w-0 gap-3">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="text-label font-bold text-foreground">Reproducibility</h2>
        {view.results.length > 0 && (
          <Badge tone={diffCount > 0 ? "warning" : "success"} size="sm">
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
            <li key={item.id} className="flex flex-col gap-2 py-2 first:pt-0 last:pb-0">
              <div className="flex flex-wrap items-center gap-2 text-caption">
                <Badge tone={reproTone(item.status)} size="sm">
                  {item.status}
                </Badge>
                <span className="font-mono font-semibold text-foreground">{item.outputName}</span>
                <span className="text-muted-foreground">{item.system}</span>
                <a
                  href={changeHref(path, item.commitId)}
                  className="font-mono text-accent hover:text-accent-hover hover:underline"
                >
                  {shortId(item.commitId)}
                </a>
                {item.hasNars && (
                  <Badge tone="outline" size="sm">
                    NARs retained
                  </Badge>
                )}
                <span className="ms-auto text-muted-foreground">
                  <Time value={item.checkedAt} />
                </span>
              </div>

              {item.diffFiles.length > 0 && (
                <details className="text-caption" open={item.status === "differs"}>
                  <summary className="cursor-pointer font-medium text-foreground">
                    NAR file differences ({item.diffFiles.length})
                  </summary>
                  <div className="mt-1.5 overflow-x-auto">
                    <Table>
                      <TableHeader>
                        <TableRow>
                          <TableHead>Change</TableHead>
                          <TableHead>Path in NAR</TableHead>
                          <TableHead>Original</TableHead>
                          <TableHead>Rebuild (.check)</TableHead>
                        </TableRow>
                      </TableHeader>
                      <TableBody>
                        {item.diffFiles.map((file) => (
                          <TableRow key={`${file.kind}:${file.path}`}>
                            <TableCell>
                              <Badge
                                size="sm"
                                tone={
                                  file.kind === "added"
                                    ? "success"
                                    : file.kind === "removed"
                                      ? "danger"
                                      : "warning"
                                }
                              >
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
                </details>
              )}
            </li>
          ))}
        </ul>
      )}
    </Card>
  );
}
