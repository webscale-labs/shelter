// Writes `models/ci_jobs.traces.json`: the traces of `driverStep` and the steps like it of `models/ci_jobs.qnt` that
// `src/server/ci_model.rs` replays against the server, so that its tests need no Quint. Run it after every
// change of the model, whose hash the file has.
//
// Usage: [QUINT=<path of Quint 0.35>] node scripts/ci-traces.mjs
//
// It simulates many traces with fixed seeds, and keeps the few that together have every change that a step
// made, and then as many others as fit, each up to its last step that no other trace has.

import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const MODEL = resolve(import.meta.dirname, "../models/ci_jobs.qnt");
const OUTPUT = MODEL.replace(/qnt$/, "traces.json");
/** How many batches of each kind of step. */
const BATCHES = { driverStep: 22, missStep: 1, heldStep: 8 };
const TRACES = 100;
const STEPS = 60;
/** The most bytes of all steps. */
const SIZE = 180_000;

/** The choices of each action, in the order in which a step names them. */
const CHOICES = {
  claim: ["r", "j", "arrives"],
  idle: ["r"],
  heartbeat: ["l", "answered"],
  enter: ["l"],
  progress: ["l"],
  useSecret: ["l"],
  finish: ["l", "out"],
  report: ["l"],
  store: ["j"],
  refuse: ["refusing"],
  setRights: ["r", "right"],
  takeOver: ["r"],
  die: ["r"],
  push: [],
  tick: [],
  reap: [],
  restart: [],
  stop: [],
  cancel: [],
  deleteProject: [],
};

/** A value of the Informal Trace Format as plain JavaScript. */
function plain(value) {
  if (typeof value !== "object" || value === null) return value;
  if ("#bigint" in value) return Number(value["#bigint"]);
  if ("#map" in value) return Object.fromEntries(value["#map"].map(([key, item]) => [plain(key), plain(item)]));
  if ("#set" in value) return value["#set"].map(plain);
  if ("#tup" in value) return value["#tup"].map(plain);
  return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, plain(item)]));
}

/** What the server has to show for a state, by name. */
function shown(state) {
  const all = { current: String(state.current), audit: state.audit.map((entry) => entry.join(" ")).sort().join(",") };
  for (const [job, row] of Object.entries(state.rows)) {
    const lives = row.until > state.now;
    all[job] =
      row.status === "running"
        ? `running ${row.lease} ${row.confirmed} ${lives || row.runner === 0} ${row.starts} ${row.missed} ${row.log}`
        : row.status === "queued"
          ? `queued ${row.starts} ${row.missed}`
          : row.status;
    if (row.push > 0) all[job] += ` of ${row.push}`;
  }
  return all;
}

const kind = (job) => (job === "1" ? "check" : job <= "3" ? "build" : "effect");

/**
 * The kinds of a step that a server could get wrong: what it changed, and that with the choices and the
 * state of the runner.
 */
function features(action, picks, before, after) {
  const lease = picks.l && before.works[picks.l];
  const row = before.rows[lease ? lease.job : picks.j];
  const changes = [];
  for (const [job, row] of Object.entries(after.rows)) {
    const old = before.rows[job];
    if (["starts", "missed", "status", "lease", "held", "confirmed", "push"].every((key) => old[key] === row[key])) continue;
    const from = [old.status, old.confirmed, old.held, old.lease === 0, old.starts, old.missed];
    changes.push([kind(job), ...from, "to", row.status, row.lease === 0, row.starts, row.push - old.push].join(" "));
  }
  changes.push(`audit ${after.audit.length - before.audit.length}`, `current ${after.current - before.current}`);
  if (action === "idle") {
    const rows = Object.entries(before.rows);
    const waits = rows.filter(([, row]) => row.status === "queued").map(([job]) => kind(job));
    const effect = rows.find(([job, row]) => kind(job) === "effect" && row.status === "running");
    changes.push([...new Set(waits), effect?.[1].lease === 0, before.rights[picks.r]].join(" "));
  }
  const about = [picks.out, picks.right, picks.answered, picks.arrives, before.rights[picks.r]];
  if (lease) {
    const { runner, phase, out, used } = lease;
    about.push(runner === 0, before.rights[runner], phase, out, used, row.lease === picks.l, row.held);
  }
  if (row) about.push(row.status, row.confirmed, row.starts, row.missed > 0);
  return [changes.map((change) => `${action} ${change}`), [[action, ...changes, ...about].join("|")]];
}

function readTrace(file) {
  const { states } = JSON.parse(readFileSync(file, "utf8"));
  let before = plain(states[0].s);
  const steps = [];
  const kinds = [];
  /** The steps since the last change, which would do nothing again. */
  let idle = new Set();
  for (const state of states.slice(1)) {
    const after = plain(state.s);
    const action = state["mbt::actionTaken"];
    if (!(action in CHOICES)) throw new Error(`the model took the unknown action ${action}`);
    const taken = Object.entries(plain(state["mbt::nondetPicks"])).filter(([, pick]) => pick.tag === "Some");
    const picks = Object.fromEntries(taken.map(([name, pick]) => [name, pick.value]));
    const [old, now] = [shown(before), shown(after)];
    const changes = Object.fromEntries(Object.entries(now).filter(([name, value]) => old[name] !== value));
    if (action === "progress" || (action === "heartbeat" && picks.answered)) {
      const row = after.rows[after.works[picks.l].job];
      const has = row.status === "running" && row.lease === picks.l;
      changes.answer = after.works[picks.l].phase === "running" ? "kept" : has ? "cancelled" : "refused";
    }
    const missing = CHOICES[action].find((name) => !(name in picks));
    if (missing) throw new Error(`${action} has no choice named ${missing}`);
    const step = [action, ...CHOICES[action].map((name) => picks[name])].join(" ");
    if (JSON.stringify(before) !== JSON.stringify(after)) idle = new Set();
    else if (idle.has(step)) continue;
    else idle.add(step);
    steps.push([step, changes]);
    kinds.push(features(action, picks, before, after));
    before = after;
  }
  const { local, same, keeps } = plain(states[0].s);
  return { local, same, keeps, steps, kinds };
}

const directory = mkdtempSync(join(tmpdir(), "ci-traces-"));
const traces = [];
try {
  const batches = Object.entries(BATCHES).flatMap(([step, count]) => Array(count).fill(step));
  for (const [batch, step] of batches.entries()) {
    const options = `--mbt --no-invariant --init driverInit --step ${step} --verbosity 0`;
    const limits = `--max-samples ${TRACES} --n-traces ${TRACES} --max-steps ${STEPS} --seed 0x${(batch + 1).toString(16)}`;
    const args = ["run", MODEL, ...options.split(" "), ...limits.split(" ")];
    execFileSync(process.env.QUINT ?? "quint", [...args, "--out-itf", join(directory, "{seq}.itf.json")], {
      stdio: ["ignore", "ignore", "inherit"],
    });
    for (const file of readdirSync(directory).sort()) {
      traces.push(readTrace(join(directory, file)));
      rmSync(join(directory, file));
    }
  }
} finally {
  rmSync(directory, { recursive: true, force: true });
}

const seen = new Set();
const kept = [];
let size = 0;
/** Keeps traces until they have every kind of step, those with the most new ones for each step first. */
function keep(level) {
  while (size < SIZE) {
    let best;
    for (const trace of traces) {
      const fresh = new Set();
      trace.kinds.forEach((names, index) => {
        const more = names[level].filter((name) => !seen.has(name) && !fresh.has(name));
        if (more.length === 0) return;
        for (const name of more) fresh.add(name);
        const worth = fresh.size / (index + 8);
        if (!best || worth > best.worth) best = { worth, trace, length: index + 1 };
      });
    }
    if (!best) return;
    const { trace, length } = best;
    for (const names of trace.kinds.slice(0, length)) for (const name of names.flat()) seen.add(name);
    const steps = trace.steps.slice(0, length);
    const { local, same, keeps } = trace;
    kept.push({ local, same, keeps, steps });
    size += JSON.stringify(steps).length;
  }
}
keep(0);
const needed = kept.length;
keep(1);

const hash = createHash("sha256").update(readFileSync(MODEL)).digest("hex");
const lines = kept.map((trace) => JSON.stringify(trace)).join(",\n");
writeFileSync(OUTPUT, `{"model":"${hash}","traces":[\n${lines}\n]}\n`);
const steps = kept.reduce((sum, trace) => sum + trace.steps.length, 0);
console.log(`${needed} of ${kept.length} traces have every change: ${steps} steps, ${size} bytes`);
