import { expect, test } from "bun:test";

import type { BuildGraph, BuildNode, BuildNodeStatus } from "$/ci_graph";
import { MAX_DEPTH, MAX_ERROR_LENGTH, MAX_LOG_LENGTH, MAX_NAME_LENGTH, MAX_SUBTESTS, nixosTests, type Subtest } from "@/lib/nixos-test";

/**
 * The ends of logs of real runs, through Nix 2.34 and ROM as in the guest: `new-*` with the test driver of
 * nixpkgs f4a03c00, the others with that of c9fe7d12, which prints no times.
 */
const fixture = (name: string) => Bun.file(`${import.meta.dir}/nixos-tests/${name}.txt`).text();

const node = (label: string, status: BuildNodeStatus, hash = "a"): BuildNode => ({
  id: 1, parentId: null, kind: "build", label, drvPath: `/nix/store/${hash.repeat(32)}-${label}.drv`, phase: null, status, startedMs: 0,
  elapsedMs: status === "running" ? null : 17_000, logLines: [], logTruncated: false, phases: [],
});
const graph = (nodes: BuildNode[], truncatedNodes = false): BuildGraph => ({
  summary: { total: nodes.length, running: 0, succeeded: 0, failed: 0, substituted: 0, truncatedNodes }, nodes, diagnostics: [],
});
const passed = (name: string, durationMs: number, depth = 0): Subtest => ({ name, depth, status: "passed", durationMs, error: null });
const failed = (name: string, error: string | null, depth = 0): Subtest => ({ name, depth, status: "failed", durationMs: null, error });
const lines = (...text: string[]) => text.map((line) => `vm-test-run-a> ${line}\n`).join("");
const statuses = (log: string, status: BuildNodeStatus) => nixosTests(log, graph([node("vm-test-run-a", status)]), status === "running" ? "running" : "failed")[0]!.subtests.map((subtest) => subtest.status);

const missing = "command `curl -sf localhost/missing` failed (exit code 22)";
test.each([
  ["passes", "succeeded", null, [
    passed("boots", 14_320),
    passed("serves the start page", 90),
    passed("with its headers", 30, 1),
    passed("restarts, in time", 90),
  ]],
  // Nix repeats the last lines, which counts for nothing.
  ["fails", "failed", `RequestedAssertionFailed: ${missing}`, [
    passed("boots", 15_190),
    failed("serves the site", missing),
    failed("finds the page", missing, 1),
  ]],
  ["outside", "failed", "RequestedAssertionFailed: command `false` failed (exit code 1)", [passed("boots", 16_140)]],
  ["new-passes", "succeeded", null, [
    passed("boots", 14_620),
    passed("serves the start page", 20),
    passed("with its headers ", 20, 1),
  ]],
  ["new-asserts", "failed", "AssertionError: another page", [passed("boots", 15_160), failed("serves the start page", "another page")]],
  [
    "new-command",
    "failed",
    "RequestedAssertionFailed: command `\n        curl -sf localhost/missing |\n          grep nginx\n    ` failed (exit code 1)",
    [passed("boots", 14_670), failed("serves the site", null)],
  ],
] as const)("the log of a real run: %s", async (name, status, error, subtests) => {
  const label = `vm-test-run-web-${name.replace("new-", "")}`;
  expect(nixosTests(await fixture(name), graph([node(label, status)]), status === "failed" ? "failed" : "passed")).toEqual([
    { name: label, status: status === "failed" ? "failed" : "passed", durationMs: 17_000, error, hidden: 0, cut: true, subtests: [...subtests] },
  ]);
});

test("only a job that ended says how a test ended", () => {
  const ok = lines("run the VM test script", "subtest: a", "(finished: subtest: a, in 1.00 seconds)", "test script finished in 1.00s");
  const bad = ok + lines("Traceback (most recent call last):", '  File "<string>", line 5', "AssertionError: another page");
  const of = (log: string, build: BuildGraph | null, job: string) => {
    const { status, error } = nixosTests(log, build, job)[0]!;
    return [status, error];
  };
  const ended = graph([node("vm-test-run-a", "succeeded")]);
  const failed = graph([node("vm-test-run-a", "failed")]);
  // A machine that can't be stopped fails the build after the script.
  expect(of(ok, failed, "failed")).toEqual(["failed", null]);
  expect(of(ok, ended, "failed")).toEqual(["passed", null]);
  // Nix names the builds that failed once all are done, so one that ended may be one of them.
  const why = "AssertionError: another page";
  for (const job of ["running", "timed_out", "error"]) {
    expect(of(bad, ended, job)).toEqual([null, why]);
    expect(of(ok, ended, job)).toEqual([null, null]);
  }
  // A job that ran out of time counts what still ran as failed.
  expect(of(ok, failed, "timed_out")).toEqual([null, null]);
  // The log and the graph disagree.
  expect(of(bad, ended, "failed")).toEqual([null, why]);
  expect(of(bad, ended, "passed")).toEqual(["passed", null]);
  expect(of(ok, graph([node("vm-test-run-a", "running")]), "running")).toEqual(["running", null]);
  // The graph lacks the step, or maybe another one with this name.
  expect(of(ok, graph([node("vm-test-run-b", "failed")]), "failed")).toEqual([null, null]);
  expect(of(ok, null, "failed")).toEqual([null, null]);
  for (const job of ["passed", "failed", "running"]) {
    expect(of(bad, graph([node("vm-test-run-a", "succeeded")], true), job)).toEqual([null, why]);
  }
});

test("two tests with one name show nothing", () => {
  const log = lines("subtest: x", "subtest: x", "(finished: subtest: x, in 1.00 seconds)");
  expect(nixosTests(log, graph([node("vm-test-run-a", "succeeded", "a"), node("vm-test-run-a", "failed", "b")]), "failed")).toEqual([]);
  const twice = lines("run the VM test script", "subtest: x", "run the VM test script", "subtest: x");
  expect(nixosTests(twice, null, "failed")).toEqual([]);
  expect(nixosTests(twice, graph([node("vm-test-run-a", "failed")], true), "failed")).toEqual([]);
});

test("a test that is built again shows its last run", () => {
  const run = (name: string) => lines("run the VM test script", `subtest: ${name}`, `!!! Test "${name}" failed with error: "no"`);
  const nodes = [node("vm-test-run-a", "succeeded"), node("vm-test-run-a", "failed")];
  expect(nixosTests(run("first") + run("second"), graph(nodes), "failed")).toMatchObject([
    { status: "failed", cut: false, subtests: [{ name: "second" }] },
  ]);
});

test("a log that is cut anywhere, at its start or while it grows", async () => {
  const log = await fixture("fails");
  const nodes = graph([node("vm-test-run-web-fails", "failed")]);
  const all = nixosTests(log, nodes, "failed")[0]!.subtests;
  for (let at = 0; at <= log.length; at++) {
    for (const found of nixosTests(log.slice(at), nodes, "failed")) {
      for (const { name, status } of found.subtests) expect(all).toContainEqual(expect.objectContaining({ name, status }));
    }
    for (const found of nixosTests(log.slice(0, at), null, "failed")) {
      for (const { name } of found.subtests) expect(all.some((subtest) => subtest.name.startsWith(name))).toBe(true);
    }
  }
});

test("a running test", () => {
  // The log may have lost the start of its only subtest.
  const [headless] = nixosTests(lines("machine # booting"), graph([node("vm-test-run-a", "running")]), "running");
  expect(headless).toMatchObject({ status: "running", subtests: [], cut: true });
  expect(nixosTests(lines("run the VM test script", "machine # booting"), graph([node("vm-test-run-a", "running")]), "running")).toEqual([]);

  const open = lines("subtest: a", "(finished: subtest: a, in 1.00 seconds)", "subtest: b");
  expect(statuses(open, "running")).toEqual(["passed", "running"]);
  expect(statuses(open, "failed")).toEqual(["passed", "unfinished"]);
  // The script caught the failure and goes on.
  const caught = lines("subtest: a", '!!! Test "a" failed with error: "no"', "subtest: b");
  expect(statuses(caught, "running")).toEqual(["failed", "running"]);
});

test("nothing for a log of anything else", () => {
  for (const log of [
    "",
    "subtest: a\n(finished: subtest: a, in 1.00 seconds)\n",
    "> subtest: a\n",
    "hello> subtest: a\nhello> (finished: subtest: a, in 1.00 seconds)\n",
    "vm-test-run-a> machine # subtest: a\n",
    "vm-test-run-a> machine: starting vm\nvm-test-run-a> test script finished in 1.00s\n",
  ]) expect(nixosTests(log, null, "failed")).toEqual([]);
});

test("two tests whose lines are mixed", () => {
  const found = nixosTests(
    "vm-test-run-a> subtest: x\ncontainer-test-run-b> subtest: x\nvm-test-run-a> (finished: subtest: x, in 1.00 seconds)\n",
    null,
    "failed",
  );
  expect(found.map(({ name, subtests }) => [name, subtests[0]!.status])).toEqual([
    ["vm-test-run-a", "passed"],
    ["container-test-run-b", "unfinished"],
  ]);
});

test("limits", () => {
  const one = (...text: string[]) => nixosTests(lines(...text), null, "failed")[0]!;
  const named = (length: number) => one(`subtest: ${"n".repeat(length)}`).subtests[0]!.name;
  expect(named(MAX_NAME_LENGTH)).toBe("n".repeat(MAX_NAME_LENGTH));
  expect(named(MAX_NAME_LENGTH + 1)).toBe(`${"n".repeat(MAX_NAME_LENGTH)}…`);
  const error = (length: number) => one(`!!! Test "a" failed with error: "${"e".repeat(length)}"`).subtests[0]!.error;
  expect(error(MAX_ERROR_LENGTH)).toBe("e".repeat(MAX_ERROR_LENGTH));
  expect(error(MAX_ERROR_LENGTH + 1)).toBe(`${"e".repeat(MAX_ERROR_LENGTH)}…`);
  const trace = (...rest: string[]) => one("subtest: a", "!!! Traceback (most recent call last):", "!!! Error: e", ...rest.map((line) => `!!! ${line}`)).error!;
  expect(trace("e".repeat(MAX_ERROR_LENGTH - 9))).toHaveLength(MAX_ERROR_LENGTH);
  expect(trace("e".repeat(MAX_ERROR_LENGTH - 8), "more")).toBe(`${trace("e".repeat(MAX_ERROR_LENGTH - 9))}…`);

  const many = (count: number) => one(...Array.from({ length: count }, (_, index) => `(finished: subtest: ${index}, in 0.01 seconds)`));
  expect(many(MAX_SUBTESTS)).toMatchObject({ hidden: 0, subtests: { length: MAX_SUBTESTS } });
  expect(many(MAX_SUBTESTS + 1)).toMatchObject({ hidden: 1, subtests: { length: MAX_SUBTESTS } });
  expect(many(MAX_SUBTESTS + 1).subtests[0]!.name).toBe("1");

  // Each level past the limit still ends once.
  const levels = Array.from({ length: MAX_DEPTH + 2 }, (_, index) => index);
  const nested = one(...levels.map((level) => `subtest: ${level}`), ...levels.toReversed().map((level) => `(finished: subtest: ${level}, in 0.01 seconds)`));
  expect(nested.subtests.map(({ depth, status }) => [depth, status])).toEqual(levels.map((level) => [Math.min(level, MAX_DEPTH), "passed"]));

  const line = lines("subtest: a");
  expect(nixosTests(line + "x".repeat(MAX_LOG_LENGTH - line.length), null, "failed")).toHaveLength(1);
  expect(nixosTests(line + "x".repeat(MAX_LOG_LENGTH - line.length + 1), null, "failed")).toEqual([]);
});

test("hostile logs of the full length take little time", () => {
  const fill = (part: string) => lines("subtest: a") + part.repeat(Math.ceil(MAX_LOG_LENGTH / part.length)).slice(-MAX_LOG_LENGTH + 100);
  const logs = [
    lines("subtest: a"),
    lines(`!!! Test "a" failed with error: "`),
    lines("!!! Traceback (most recent call last):", "!!! Error: a"),
    "vm-test-run-",
    "vm-test-run-a> (finished: subtest: , in 1.00 seconds",
    `vm-test-run-a> !!! Test ""`,
    '" failed with error: "',
    "\n",
    " ",
    '"',
  ].map(fill);
  const half = MAX_LOG_LENGTH / 2;
  logs.push(`${lines("subtest: a")}vm-test-run-a> (finished: subtest: ${", in 1.00 seconds".repeat(MAX_LOG_LENGTH / 20)}`);
  logs.push(`vm-test-run-a> !!! Test "${'" failed with error: "'.repeat(MAX_LOG_LENGTH / 25)}`);
  logs.push(`vm-test-run-a> subtest: a\nvm-test-run-a> ${" ".repeat(MAX_LOG_LENGTH - 50)}x`);
  logs.push(lines("subtest: a").repeat(half / 26) + lines("(finished: subtest: b, in 1.00 seconds)").repeat(half / 56));
  for (const log of logs) {
    const start = process.cpuUsage();
    nixosTests(log, null, "failed");
    expect(process.cpuUsage(start).user / 1000).toBeLessThan(300);
  }
});
