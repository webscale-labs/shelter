"use client";

import * as React from "react";
import { type CveFinding, type OutputCveReport, type TrunkCveReport, trunkCveReport } from "$/ci_cve";
import { errorMessage } from "@/components/problem";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Time } from "@/components/time";
import { copyWithToast } from "@/lib/clipboard";
import { tomlString } from "@/lib/commands";
import { plural, shortId } from "@/lib/format";
import { changeHref } from "@/lib/project-route";

function severityTone(severity: string | null): "danger" | "warning" | "neutral" {
  const s = (severity ?? "").toLowerCase();
  if (s === "critical" || s === "high") return "danger";
  if (s === "medium" || s === "moderate") return "warning";
  return "neutral";
}

function vulnixWhitelistSnippet(finding: CveFinding): string {
  const pkg = tomlString(`${finding.package}-${finding.version}`);
  return `[${pkg}]\ncve = [${tomlString(finding.cveId)}]\ncomment = "Reviewed on Shelter"\n`;
}

/** Rows of an output shown before "Show all". */
const SHOWN = 25;

/** What the badge of the card says: a report that scanned nothing never looks clean. */
function summary(report: TrunkCveReport): { text: string; tone: "danger" | "warning" | "success" | "neutral" } {
  switch (report.state) {
    case "no_database":
    case "database_unreadable":
      return { text: "Not scanned", tone: "warning" };
    case "nothing_built":
      return { text: "Nothing built yet", tone: "neutral" };
    case "scanned": {
      const total = report.totalCves ?? 0;
      if (total > 0) return { text: `${total} known ${plural(total, "CVE")}`, tone: "danger" };
      const scanned = report.outputs.filter((output) => output.builtCommit !== null).length;
      const text = `0 known CVEs in ${scanned} scanned ${plural(scanned, "output")}`;
      return { text, tone: scanned === report.outputs.length ? "success" : "neutral" };
    }
  }
}

/** Why the report has gaps, or `null` for a complete one. */
function gap(report: TrunkCveReport): string | null {
  switch (report.state) {
    case "no_database":
      return "This server has no vulnerability database, so known CVEs are not checked. An administrator can set SHELTER_VULN_FEED_URL.";
    case "database_unreadable":
      return "The server can't read its vulnerability database, so known CVEs are not checked.";
    case "nothing_built":
      return "CI has recorded no closure of trunk's outputs to scan.";
    case "scanned": {
      const missing = report.outputs.filter((output) => output.builtCommit === null);
      if (missing.length === 0) return null;
      const names = missing.slice(0, 5).map((output) => `${output.attr} (${output.system})`);
      const more = missing.length - names.length;
      return `Not scanned, because CI recorded no closure: ${names.join(", ")}${more > 0 ? `, and ${more} more` : ""}.`;
    }
  }
}

/**
 * The known CVEs of what trunk builds: the total, the vulnerable packages of each output with a
 * filter, and a button that copies a `.vulnix.toml` whitelist entry. It says which outputs were
 * not scanned.
 */
export function FlakeCveCard({ path }: { path: string }) {
  const [loaded, setLoaded] = React.useState<{ path: string; report: TrunkCveReport | string } | null>(null);
  const [filter, setFilter] = React.useState("");

  React.useEffect(() => {
    let active = true;
    const show = (report: TrunkCveReport | string) => {
      if (active) setLoaded({ path, report });
    };
    trunkCveReport(path).then(show, (error: unknown) => show(errorMessage(error)));
    return () => {
      active = false;
    };
  }, [path]);

  if (loaded === null || loaded.path !== path) return null;
  const { report } = loaded;
  if (typeof report === "string") {
    return (
      <Card className="min-w-0 gap-3">
        <h2 className="text-label font-bold text-foreground">Security &amp; CVEs</h2>
        <p className="text-caption text-muted-foreground">Could not load the CVE report: {report}</p>
      </Card>
    );
  }
  // A project without packages has nothing to say here.
  if (report.commitId === null || (report.state === "nothing_built" && report.outputs.length === 0)) return null;

  const query = filter.trim().toLowerCase();
  const matches = (output: OutputCveReport, finding: CveFinding) =>
    [finding.cveId, finding.package, finding.severity ?? "", output.attr].some((text) =>
      text.toLowerCase().includes(query),
    );
  const outputs = report.outputs
    .map((output) => ({ ...output, findings: output.findings.filter((finding) => matches(output, finding)) }))
    .filter((output) => output.findings.length > 0);
  const hasFindings = report.outputs.some((output) => output.findings.length > 0);
  const badge = summary(report);
  const missing = gap(report);

  return (
    <Card className="min-w-0 gap-3">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="text-label font-bold text-foreground">Security &amp; CVEs</h2>
        <Badge tone={badge.tone} size="sm">
          {badge.text}
        </Badge>
        <a
          href={changeHref(path, report.commitId)}
          className="font-mono text-caption text-accent hover:text-accent-hover hover:underline"
        >
          trunk {shortId(report.commitId)}
        </a>
        {report.databaseUpdatedAt !== null && (
          <span className="text-caption text-muted-foreground">
            <Time value={report.databaseUpdatedAt} format="narrow" prefix="database from" />
          </span>
        )}
        {hasFindings && (
          <Input
            aria-label="Filter CVEs by ID, package, or severity"
            value={filter}
            onChange={(event) => setFilter(event.target.value)}
            placeholder="Filter CVE, package, severity…"
            className="ms-auto max-w-56 text-caption"
          />
        )}
      </div>

      {report.behind && (
        <p className="text-caption text-muted-foreground">Trunk has a newer commit that CI has not evaluated yet.</p>
      )}
      {missing !== null && <p className="text-caption text-muted-foreground">{missing}</p>}
      {report.whitelistProblems.map((problem) => (
        <p key={problem} className="text-caption text-warning">
          Ignored a whitelist entry. {problem}
        </p>
      ))}
      {hasFindings && outputs.length === 0 && (
        <p className="text-caption text-muted-foreground">No CVEs match &ldquo;{filter}&rdquo;.</p>
      )}
      {outputs.map((output) => (
        <OutputCves key={`${output.system}:${output.attr}`} path={path} output={output} />
      ))}
    </Card>
  );
}

function OutputCves({ path, output }: { path: string; output: OutputCveReport }) {
  const [all, setAll] = React.useState(false);
  const shown = all ? output.findings : output.findings.slice(0, SHOWN);
  return (
    <div className="flex flex-col gap-1.5">
      <div className="flex flex-wrap items-center gap-2 text-caption">
        <span className="font-mono font-semibold text-foreground">{output.attr}</span>
        <span className="text-muted-foreground">{output.system}</span>
        {output.builtCommit !== null && (
          <a
            href={changeHref(path, output.builtCommit)}
            className="text-muted-foreground hover:text-foreground hover:underline"
          >
            built at <span className="font-mono">{shortId(output.builtCommit)}</span>
          </a>
        )}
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
            {shown.map((finding) => (
              <TableRow key={`${finding.cveId}:${finding.package}:${finding.version}`}>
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
      {output.findings.length > shown.length && (
        <Button type="button" size="sm" variant="ghost" className="self-start" onClick={() => setAll(true)}>
          Show all {output.findings.length}
        </Button>
      )}
    </div>
  );
}
