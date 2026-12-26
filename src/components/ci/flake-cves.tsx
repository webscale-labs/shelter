"use client";

import * as React from "react";
import { type CveFinding, type TrunkCveReport, trunkCveReport } from "$/ci_cve";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { copyWithToast } from "@/lib/clipboard";
import { shortId } from "@/lib/format";
import { changeHref } from "@/lib/project-route";

function severityTone(severity: string | null): "danger" | "warning" | "neutral" {
  const s = (severity ?? "").toLowerCase();
  if (s === "critical" || s === "high") return "danger";
  if (s === "medium" || s === "moderate") return "warning";
  return "neutral";
}

function vulnixWhitelistSnippet(finding: CveFinding): string {
  const pkg = `${finding.package}-${finding.version}`;
  return `["${pkg}"]\ncve = ["${finding.cveId}"]\ncomment = "Reviewed on Shelter"\n`;
}

/**
 * Trunk Security & CVE inventory card on the Flake page: shows total known CVEs across built
 * trunk closures, lets users filter by CVE ID/package/severity, and copies `.vulnix.toml`
 * whitelist snippets in one click.
 */
export function FlakeCveCard({ path }: { path: string }) {
  const [report, setReport] = React.useState<TrunkCveReport | null>(null);
  const [filter, setFilter] = React.useState("");

  React.useEffect(() => {
    let active = true;
    trunkCveReport(path).then(
      (data) => {
        if (active) setReport(data);
      },
      () => {
        if (active) setReport(null);
      },
    );
    return () => {
      active = false;
    };
  }, [path]);

  if (!report || report.outputs.length === 0) return null;

  const query = filter.trim().toLowerCase();
  const filteredOutputs = report.outputs
    .map((output) => ({
      ...output,
      findings: query
        ? output.findings.filter(
            (f) =>
              f.cveId.toLowerCase().includes(query) ||
              f.package.toLowerCase().includes(query) ||
              (f.severity ?? "").toLowerCase().includes(query) ||
              output.attr.toLowerCase().includes(query),
          )
        : output.findings,
    }))
    .filter((output) => output.findings.length > 0);

  return (
    <Card className="min-w-0 gap-3">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="text-label font-bold text-foreground">Security &amp; CVEs</h2>
        <Badge tone={report.totalCves > 0 ? "danger" : "success"} size="sm">
          {report.totalCves === 0
            ? `0 known CVEs across ${report.outputs.length} ${report.outputs.length === 1 ? "output" : "outputs"}`
            : `${report.totalCves} known ${report.totalCves === 1 ? "CVE" : "CVEs"}`}
        </Badge>
        {report.commitId && (
          <a
            href={changeHref(path, report.commitId)}
            className="font-mono text-caption text-accent hover:text-accent-hover hover:underline"
          >
            trunk {shortId(report.commitId)}
          </a>
        )}
        {report.totalCves > 0 && (
          <Input
            aria-label="Filter CVEs by ID, package, or severity"
            value={filter}
            onChange={(event) => setFilter(event.target.value)}
            placeholder="Filter CVE, package, severity…"
            className="ms-auto max-w-56 text-caption"
          />
        )}
      </div>

      {report.totalCves > 0 && filteredOutputs.length === 0 && (
        <p className="text-caption text-muted-foreground">No CVEs match &ldquo;{filter}&rdquo;.</p>
      )}

      {filteredOutputs.map((output) => (
        <div key={`${output.system}:${output.attr}`} className="flex flex-col gap-1.5">
          <div className="flex flex-wrap items-center gap-2 text-caption">
            <span className="font-mono font-semibold text-foreground">{output.attr}</span>
            <span className="text-muted-foreground">{output.system}</span>
            {output.whitelistedCount > 0 && (
              <Badge tone="outline" size="sm">
                {output.whitelistedCount} whitelisted
              </Badge>
            )}
          </div>
          <div className="overflow-x-auto">
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>CVE</TableHead>
                  <TableHead>Package</TableHead>
                  <TableHead>Severity</TableHead>
                  <TableHead className="w-0 text-right">Whitelist</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {output.findings.map((finding) => (
                  <TableRow key={`${output.attr}:${finding.cveId}:${finding.storePath}`}>
                    <TableCell className="font-mono font-semibold" title={finding.summary ?? undefined}>
                      {finding.cveId}
                    </TableCell>
                    <TableCell className="font-mono">
                      {finding.package} {finding.version}
                    </TableCell>
                    <TableCell>
                      <Badge tone={severityTone(finding.severity)} size="sm">
                        {finding.severity ?? "unknown"}
                      </Badge>
                    </TableCell>
                    <TableCell className="text-right">
                      <Button
                        type="button"
                        size="sm"
                        variant="ghost"
                        onClick={() =>
                          copyWithToast(
                            vulnixWhitelistSnippet(finding),
                            `Copied .vulnix.toml entry for ${finding.cveId}`,
                          )
                        }
                      >
                        Copy TOML
                      </Button>
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </div>
        </div>
      ))}
    </Card>
  );
}
