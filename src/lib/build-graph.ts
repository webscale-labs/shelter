import type { CheckRun, CheckStreamEvent } from "$/ci";
import type { BuildGraph, BuildGraphDelta, BuildNode } from "$/ci_graph";

/** Applies an incremental SSE `BuildGraphDelta` onto the previous client `BuildGraph`. */
function applyGraphDelta(prev: BuildGraph | null, delta: BuildGraphDelta): BuildGraph {
  const byId = new Map<number, BuildNode>((prev?.nodes ?? []).map((node) => [node.id, node]));
  for (const node of delta.upserted) {
    byId.set(node.id, node);
  }
  const nodes = [...byId.values()].sort((a, b) => a.id - b.id);
  const diagnostics = [...(prev?.diagnostics ?? []), ...delta.newDiagnostics];
  return {
    summary: delta.summary,
    nodes,
    diagnostics,
    // Known once the run is over, when the page asks for the whole graph.
    wrongHashes: prev?.wrongHashes ?? [],
  };
}

/** Replays incremental `CheckStreamEvent` SSE frames starting from `initialRun`. */
export function reduceCheckStream(
  events: readonly { value: CheckStreamEvent }[],
  initialRun: CheckRun | null,
): { run: CheckRun | null; graph: BuildGraph | null } {
  let run = initialRun;
  let graph: BuildGraph | null = null;
  for (const { value } of events) {
    // The deltas after a snapshot continue from its graph, also when it has none.
    if (value.snapshot !== null) {
      run = value.snapshot;
      graph = value.snapshotGraph;
    }
    if (run !== null) {
      if (value.logReset !== null) {
        run = { ...run, log: value.logReset };
      } else if (value.logAppend !== null) {
        run = { ...run, log: run.log + value.logAppend };
      }
    }
    if (value.graphDelta !== null) {
      graph = applyGraphDelta(graph, value.graphDelta);
    }
  }
  return { run, graph };
}
