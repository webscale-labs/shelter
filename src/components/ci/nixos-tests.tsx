import * as React from "react";
import type { BuildGraph } from "$/ci_graph";
import { LiningFigures } from "@/components/lining-figures";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { formatDuration, plural } from "@/lib/format";
import { nixosTests, type NixosTest, type Subtest, type SubtestStatus } from "@/lib/nixos-test";
import { cn } from "@/lib/utils";

const caption = "text-caption text-muted-foreground";

const STATUS = {
  passed: { label: "passed", tone: "success", icon: <span className="font-bold text-success">✓</span> },
  failed: { label: "failed", tone: "danger", icon: <span className="font-bold text-destructive">✕</span> },
  running: { label: "running", tone: "warning", icon: <BadgeDot pulse className="bg-warning" /> },
  unfinished: { label: "unfinished", tone: "neutral", icon: <span className="text-muted-foreground">–</span> },
} as const satisfies Record<SubtestStatus, unknown>;

/** How many tests one log shows. */
const MAX_TESTS = 32;

/** The subtests of the NixOS tests in the log of a job with this `status`, or nothing if it has none. */
export function NixosTests({ log, graph, status }: { log: string; graph: BuildGraph | null; status: string }) {
  const tests = React.useMemo(() => nixosTests(log, graph, status), [log, graph, status]);
  const more = tests.length - MAX_TESTS;
  return <>
    {tests.slice(0, MAX_TESTS).map((test) => <TestCard key={test.name} test={test} />)}
    {more > 0 && <p className={caption}>{more} more {plural(more, "NixOS test")} not shown.</p>}
  </>;
}

function TestCard({ test: { name, status, durationMs, error, subtests, hidden, cut } }: { test: NixosTest }) {
  const heading = React.useId();
  const list = React.useRef<HTMLOListElement>(null);
  const failed = subtests.map((subtest) => subtest.status).lastIndexOf("failed");
  // The last failure is what ended the test, and most lists are longer than their room.
  React.useEffect(() => {
    const row = list.current?.children[failed];
    if (list.current && row instanceof HTMLElement) list.current.scrollTop = row.offsetTop + row.offsetHeight - list.current.clientHeight;
  }, [failed]);
  return (
    <section aria-labelledby={heading} className="min-w-0 rounded-md border">
      <div className="flex min-w-0 items-center gap-2 px-3 py-2">
        <h4 id={heading} className="min-w-0 truncate font-mono text-caption font-semibold" title={name}>
          {name.replace(/^.*?-test-run-/, "")}
        </h4>
        {status !== null && <Badge size="sm" tone={STATUS[status].tone}>{STATUS[status].label}</Badge>}
        <Duration ms={durationMs} />
      </div>
      {(cut || hidden > 0) && (
        <p className={cn(caption, "px-3 pb-2")}>
          {hidden > 0
            ? `${hidden} earlier ${plural(hidden, "subtest")} not shown.`
            : "The log lacks the start of this test, so earlier subtests may be missing."}
        </p>
      )}
      {subtests.length > 0 && (
        <ol ref={list} className="relative max-h-96 divide-y divide-border overflow-auto border-t">
          {subtests.map((subtest, index) => (
            <SubtestRow key={index} subtest={subtest} error={subtest.error !== null && error?.includes(subtest.error) ? null : subtest.error} />
          ))}
        </ol>
      )}
      {error !== null && (
        <p className="border-t px-3 py-2 font-mono text-[12px]/[18px] whitespace-pre-wrap wrap-anywhere text-destructive">{error}</p>
      )}
    </section>
  );
}

/** `error` is what to show of the subtest's. */
function SubtestRow({ subtest: { name, depth, status, durationMs }, error }: { subtest: Subtest; error: string | null }) {
  return (
    <li className="flex min-w-0 items-start gap-2 px-3 py-1.5 text-caption" style={{ paddingInlineStart: `${0.75 + depth}rem` }}>
      <span role="img" aria-label={STATUS[status].label} className="inline-flex h-[1lh] w-4 shrink-0 items-center justify-center">
        {STATUS[status].icon}
      </span>
      <div className="min-w-0 flex-1 wrap-anywhere">
        <bdi>{name}</bdi>
        {error !== null && <p className="font-mono text-[12px]/[18px] text-destructive">{error}</p>}
      </div>
      <Duration ms={durationMs} />
    </li>
  );
}

function Duration({ ms }: { ms: number | null }) {
  if (ms === null) return null;
  return <span className={cn(caption, "ms-auto shrink-0 font-mono")}><LiningFigures>{formatDuration(ms)}</LiningFigures></span>;
}
