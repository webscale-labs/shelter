"use client";

import * as React from "react";
import { refresh, TreatServerError } from "@treatjs/client";
import { proposalCheckReport } from "$/ci";
import type { CheckReport, CheckReportHead, CheckResult } from "$/ci_report";
import { LiningFigures } from "@/components/lining-figures";
import { errorMessage } from "@/components/problem";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Collapsible, CollapsibleChevron, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import { formatSeconds, plural } from "@/lib/format";
import { cn } from "@/lib/utils";

const caption = "text-caption text-muted-foreground";

/** The groups of tests in the order they show, each test in one of them. The tests of `open` ones always show. */
const GROUPS = [
  { kind: "failed", title: "Failed", noun: () => "failed", tone: "danger", open: true },
  { kind: "error", title: "Errors", noun: (count: number) => plural(count, "error"), tone: "danger", open: true },
  { kind: "flaky", title: "Flaky", noun: () => "flaky", tone: "warning", open: false },
  { kind: "skipped", title: "Skipped", noun: () => "skipped", tone: "neutral", open: false },
  { kind: "passed", title: "Passed", noun: () => "passed", tone: "success", open: false },
] as const;

type Kind = (typeof GROUPS)[number]["kind"];

function kindOf(result: CheckResult): Kind {
  return result.status === "passed" && result.flaky ? "flaky" : result.status;
}

const format = (count: number) => count.toLocaleString("en");

/**
 * The test results of a finished run. The page has only their summary; this asks for the tests on
 * mount, so a page that renders again doesn't send them again. All text in them is the project's:
 * it shows as plain text, without links.
 */
export function CheckResults({ path, number, commit, head: { id, summary } }: {
  path: string;
  number: number;
  commit: string;
  head: CheckReportHead;
}) {
  const [report, setReport] = React.useState<CheckReport | null>(null);
  const [failure, setFailure] = React.useState<unknown>(null);
  const [attempt, setAttempt] = React.useState(0);
  const heading = React.useId();

  React.useEffect(() => {
    let active = true;
    proposalCheckReport(path, number, commit, id).then(
      (result) => { if (active) setReport(result); },
      (error: unknown) => { if (active) setFailure(error); },
    );
    return () => { active = false; };
  }, [path, number, commit, id, attempt]);

  const replaced = failure instanceof TreatServerError && failure.code === "report-not-found";
  const counts: Record<Kind, number> = { ...summary, passed: summary.passed - summary.flaky };
  const groups = GROUPS.filter(({ kind }) => counts[kind] > 0).map((group) => {
    const results = report?.results.filter((result) => kindOf(result) === group.kind) ?? [];
    return { ...group, count: counts[group.kind], results, missing: counts[group.kind] - results.length };
  });
  const cut = groups.filter(({ missing }) => missing > 0).reverse();

  return (
    <section aria-labelledby={heading} className="grid min-w-0 gap-3">
      <div className="flex flex-wrap items-center gap-2">
        <h3 id={heading} className="font-semibold">Test results</h3>
        <ul className="flex flex-wrap gap-1.5">
          {groups.map(({ kind, noun, tone, count }) => <li key={kind}><Badge size="sm" tone={tone}><LiningFigures>{`${format(count)} ${noun(count)}`}</LiningFigures></Badge></li>)}
        </ul>
      </div>
      {report ? <>
        {cut.length > 0 && <p className={caption}>
          <LiningFigures>{`Counted but not listed, to keep the report small: ${cut.map(({ missing, noun }) => `${format(missing)} ${noun(missing)}`).join(", ")}.`}</LiningFigures>
        </p>}
        {groups.map(({ kind, title, open, results, missing, count: all }) => {
          if (results.length === 0) return null;
          const count = missing > 0 ? `${format(results.length)} of ${format(all)}` : format(all);
          return open ? (
            <div key={kind} className="grid min-w-0 gap-2">
              <h4 className="font-semibold">{title} <span className="font-normal text-muted-foreground"><LiningFigures>{count}</LiningFigures></span></h4>
              <TestList results={results} />
            </div>
          ) : (
            <Collapsible key={kind} className="min-w-0">
              <h4>
                <CollapsibleTrigger className="focus-ring flex w-full items-center gap-1.5 rounded-sm py-1 text-start font-semibold outline-transparent hover:bg-secondary/50 focus-visible:outline-ring">
                  <CollapsibleChevron />
                  <span>{title} <span className="font-normal text-muted-foreground"><LiningFigures>{count}</LiningFigures></span></span>
                </CollapsibleTrigger>
              </h4>
              <CollapsibleContent>
                <div className="pt-1"><TestList results={results} /></div>
              </CollapsibleContent>
            </Collapsible>
          );
        })}
      </> : failure !== null ? (
        <div className="flex flex-wrap items-center gap-2">
          <p role="alert" className={caption}>{replaced ? "Another run has replaced this one." : `The tests could not be loaded: ${errorMessage(failure)}`}</p>
          {replaced
            ? <Button type="button" size="sm" variant="secondary" onClick={() => { refresh().catch(() => window.location.reload()); }}>Refresh</Button>
            : <Button type="button" size="sm" variant="secondary" onClick={() => { setFailure(null); setAttempt((count) => count + 1); }}>Try again</Button>}
        </div>
      ) : <p role="status" className={caption}>Loading the tests…</p>}
    </section>
  );
}

function TestList({ results }: { results: CheckResult[] }) {
  return (
    <ul className="min-w-0 divide-y divide-border rounded-md border">
      {results.map((result, index) => <Test key={index} result={result} />)}
    </ul>
  );
}

/** One test. The browser lays out only the ones on screen, since a list can have 2,000. */
function Test({ result }: { result: CheckResult }) {
  const { check, suite, name, status, durationMs, file, line, flaky, message, details } = result;
  // Whether the details may not fit their block, also on a phone. Others must not scroll: for a row
  // off screen, the browser would take their block for one that does, and stop the Tab key at it.
  const long = details !== null && (details.length > 400 || details.split("\n").length > 12);
  const place = file && (line === null ? file : `${file}:${line}`);
  const duration = durationMs === null ? null : durationMs < 1_000 ? `${durationMs}ms` : formatSeconds(durationMs);
  const facts = [`check ${check}`, suite, place, duration].filter((fact) => fact !== null);
  return (
    <li className="grid min-w-0 gap-1 px-3 py-2 [contain-intrinsic-size:auto_40px] [content-visibility:auto]">
      <div className="flex min-w-0 items-start gap-2">
        <h5 className="min-w-0 font-mono text-[13px]/[20px] font-semibold wrap-anywhere">{name}</h5>
        {flaky && status !== "passed" && <Badge size="sm" tone="warning">Flaky</Badge>}
      </div>
      <p className={`${caption} font-mono wrap-anywhere`}>
        {facts.map((fact, index) => <React.Fragment key={index}>{index > 0 && "\u00a0· "}<bdi>{fact}</bdi></React.Fragment>)}
      </p>
      {message && <p className="whitespace-pre-wrap wrap-anywhere">{message}</p>}
      {details && <pre role="group" aria-label={`Details of ${name}`} tabIndex={long ? 0 : undefined}
        className={cn("rounded-md border bg-card-muted px-3 py-2 font-mono text-[13px]/[20px] whitespace-pre-wrap wrap-anywhere",
          long && "focus-ring max-h-72 overflow-auto outline-transparent focus-visible:outline-ring")}>{details}</pre>}
    </li>
  );
}
