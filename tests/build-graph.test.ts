import { expect, test } from "bun:test";

import type { CheckRun, CheckStreamEvent } from "$/ci";
import type { BuildGraph } from "$/ci_graph";
import { reduceCheckStream } from "@/lib/build-graph";

const run = (status: CheckRun["status"], runnerName: string | null): CheckRun => ({
  status,
  log: "",
  elapsedMs: null,
  report: null,
  graph: null,
  targetSystem: null,
  runnerName,
  jobId: null,
});
const graph = (id: number): BuildGraph => ({
  summary: { total: 1, running: 1, succeeded: 0, failed: 0, substituted: 0, truncatedNodes: false },
  nodes: [
    { id, parentId: null, kind: "build", label: "x", drvPath: null, phase: null, status: "running", startedMs: 0, elapsedMs: null, logLines: [], logTruncated: false, phases: [] },
  ],
  diagnostics: [],
  wrongHashes: [],
});
const event = (part: Partial<CheckStreamEvent>) => ({
  value: { snapshot: null, snapshotGraph: null, logAppend: null, logReset: null, graphDelta: null, ...part },
});
const delta = (id: number) => event({ graphDelta: { summary: graph(id).summary, upserted: graph(id).nodes, newDiagnostics: [] } });

test("a check opened while queued shows the run that a runner took", () => {
  const events = [event({ snapshot: run("queued", null) }), event({ snapshot: run("running", "r1") }), event({ logAppend: "a" }), delta(1)];
  const reduced = reduceCheckStream(events, run("queued", null));
  expect(reduced.run).toMatchObject({ status: "running", runnerName: "r1", log: "a" });
  expect(reduced.graph?.nodes.map((node) => node.id)).toEqual([1]);
});

test("a snapshot without a graph drops the steps of the run before it", () => {
  const events = [event({ snapshot: run("running", "r1"), snapshotGraph: graph(1) }), event({ snapshot: run("running", "r2") }), delta(2)];
  expect(reduceCheckStream(events, null).graph?.nodes.map((node) => node.id)).toEqual([2]);
});
