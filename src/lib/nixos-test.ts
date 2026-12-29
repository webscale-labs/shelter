import type { BuildGraph } from "$/ci_graph";
import { isPending, isSettled } from "@/lib/sandbox-status";

/**
 * Reads the subtests of NixOS tests (`nixosTest`) out of a build log, as the test driver of nixpkgs
 * prints them (`nixos/lib/test-driver/src/test_driver/logger.py`), each line behind the name of its
 * derivation and, since autumn 2026, the time since the driver started:
 *
 *     vm-test-run-web> [15.83s] subtest: serves the page
 *     vm-test-run-web> [15.92s] (finished: subtest: serves the page, in 0.09 seconds)
 *     vm-test-run-web> [15.92s] !!! Test "serves the page" failed with error: "…"
 *
 * A test can fail in ways that its log doesn't show, also after its script. So whether it passed is known
 * from its step in the build graph, and only once the job has passed or failed: Nix names the builds that
 * failed when all are done. The project controls the whole log, and its beginning is often cut off. So this
 * takes one look at each line, keeps little of it, and gives nothing for a log without such lines, or with
 * lines of two tests that it can't tell apart.
 */

export type SubtestStatus = "passed" | "failed" | "running" | "unfinished";

export type Subtest = {
  name: string;
  /** How many subtests are around it, at most `MAX_DEPTH`. */
  depth: number;
  status: SubtestStatus;
  /** `null` unless it passed: the driver times only those. */
  durationMs: number | null;
  /** On one line. A longer one is only in `NixosTest.error`. */
  error: string | null;
};

export type NixosTest = {
  /** The name of its derivation. */
  name: string;
  /** `null` if it isn't known. */
  status: "passed" | "failed" | "running" | null;
  durationMs: number | null;
  /** The exception that ended its script. */
  error: string | null;
  subtests: Subtest[];
  /** How many earlier subtests are left out of `subtests`. */
  hidden: number;
  /** Whether the log lacks the start of this test, and maybe subtests with it. */
  cut: boolean;
};

/** What is read of a log, in UTF-16 units, from its end. The server keeps 64 KiB of one. */
export const MAX_LOG_LENGTH = 256 << 10;
/** The subtests that each test keeps, the last ones. */
export const MAX_SUBTESTS = 200;
export const MAX_DEPTH = 8;
export const MAX_NAME_LENGTH = 200;
export const MAX_ERROR_LENGTH = 500;

const DERIVATION = /^((?:container-and-vm|container|vm)-test-run-[\w+.?=-]{1,200})> /;
const TIME = /^\[\d{1,9}\.\d\ds\] /;
const FINISHED = /, in (\d{1,9}\.\d\d) seconds\)$/;
const FAILED = /^Test "(.+?)" failed with error: "(?:(.*)"$)?/;
const EXCEPTION = /^[\w.]{0,100}(?:Error|Exception|Failed|Timeout)(?:: |$)/;
const STARTED = "subtest: ";
const ENDED = "(finished: subtest: ";

type Reading = {
  subtests: Subtest[];
  open: Subtest[];
  /** How often the script of a test with this name started. */
  starts: number;
  /** Whether the last lines were a traceback, whose exception is yet to come. */
  tracing: boolean;
  error: string | null;
};

/** The tests in the `log` of a job with this `status`, whose builds are in `graph`. */
export function nixosTests(log: string, graph: BuildGraph | null, status: string): NixosTest[] {
  const tests = new Map<string, Reading>();
  const text = log.slice(-MAX_LOG_LENGTH);
  // The first line of a cut log may be the end of one.
  let start = text.length < log.length ? nextLine(text, 0) : 0;
  while (start < text.length) {
    const next = nextLine(text, start);
    const prefix = text.slice(start, start + 256).match(DERIVATION);
    if (prefix) {
      const name = prefix[1]!;
      let test = tests.get(name);
      if (!test) tests.set(name, (test = { subtests: [], open: [], starts: 0, tracing: false, error: null }));
      const line = text.slice(start + prefix[0].length, next).replace(/\r?\n$/, "");
      readLine(test, line.replace(TIME, ""));
    }
    start = next;
  }
  return [...tests].flatMap(([name, test]) => finish(name, test, graph, status) ?? []);
}

function nextLine(text: string, from: number): number {
  const end = text.indexOf("\n", from);
  return end < 0 ? text.length : end + 1;
}

function readLine(test: Reading, line: string) {
  if (line === "run the VM test script") {
    // Those of a run before are of the same test, or of no use.
    Object.assign(test, { subtests: [], open: [], starts: test.starts + 1, tracing: false, error: null });
  } else if (line.startsWith(STARTED)) {
    test.open.push(add(test, line.slice(STARTED.length)));
  } else if (line.startsWith(ENDED)) {
    const end = line.match(FINISHED);
    if (!end) return;
    const subtest = close(test, line.slice(ENDED.length, end.index));
    subtest.status = "passed";
    subtest.durationMs = Math.round(Number(end[1]) * 1000);
  } else {
    const marked = line.startsWith("!!! ");
    const text = marked ? line.slice(4) : line;
    const failed = marked ? text.match(FAILED) : null;
    if (failed) {
      const subtest = close(test, failed[1]!);
      subtest.status = "failed";
      subtest.error = failed[2] ? cut(failed[2], MAX_ERROR_LENGTH) : null;
    } else if (text === "Traceback (most recent call last):") {
      test.tracing = true;
      test.error = null;
    } else if (test.tracing && EXCEPTION.test(text)) {
      test.tracing = false;
      test.error = cut(text, MAX_ERROR_LENGTH);
    } else if (marked && test.error !== null && test.error.length <= MAX_ERROR_LENGTH) {
      test.error = cut(`${test.error}\n${text}`, MAX_ERROR_LENGTH);
    }
  }
}

function add(test: Reading, name: string): Subtest {
  const subtest: Subtest = {
    name: cut(name, MAX_NAME_LENGTH),
    depth: Math.min(test.open.length, MAX_DEPTH),
    status: "unfinished",
    durationMs: null,
    error: null,
  };
  test.subtests.push(subtest);
  return subtest;
}

/** The innermost open subtest called `name`, which ends, or a new one if the log lacks its start. */
function close(test: Reading, name: string): Subtest {
  const kept = cut(name, MAX_NAME_LENGTH);
  for (let index = test.open.length - 1; index >= 0; index--) {
    if (test.open[index]!.name === kept) return test.open.splice(index)[0]!;
  }
  return add(test, name);
}

function finish(name: string, test: Reading, graph: BuildGraph | null, job: string): NixosTest | null {
  const { subtests, open, starts, error } = test;
  // A step that is left out may be of another test with this name.
  const nodes = graph && !graph.summary.truncatedNodes ? graph.nodes : [];
  const builds = nodes.filter((node) => node.kind === "build" && node.label === name);
  const build = builds.at(-1);
  // The lines of different tests are mixed. A test that failed may be built again.
  if (build ? builds.some((other) => other.drvPath !== build.drvPath) : starts > 1) return null;
  let status: NixosTest["status"] = null;
  if (build?.status === "running" && isPending(job)) status = "running";
  else if (build?.status === "failed" && job === "failed") status = "failed";
  // A job that failed may have stopped before Nix named this one.
  else if (build?.status === "succeeded" && isSettled(job) && (job === "passed" || error === null)) status = "passed";
  const headless = starts === 0;
  // Those of a running test come and go with the end of the log.
  if (subtests.length === 0 && !(headless && status === "running")) return null;
  if (status === "running") for (const subtest of open) subtest.status = "running";
  const hidden = Math.max(0, subtests.length - MAX_SUBTESTS);
  return {
    name,
    status,
    durationMs: status === null ? null : build!.elapsedMs,
    // One that the script caught is no reason.
    error: status === "passed" || status === "running" ? null : error,
    subtests: subtests.slice(hidden),
    hidden,
    cut: headless,
  };
}

function cut(text: string, length: number): string {
  return text.length > length ? `${text.slice(0, length)}…` : text;
}
