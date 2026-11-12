import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

export const project = resolve(dirname(fileURLToPath(import.meta.url)), "..");
export const local = resolve(project, ".treat-local");
export const json = (path) => JSON.parse(readFileSync(path, "utf8"));

export function run(command, args, options = {}) {
  const result = spawnSync(command, args, {
    cwd: project,
    stdio: "inherit",
    ...options,
  });
  if (result.error) throw result.error;
  if (result.status !== 0) {
    throw new Error(`${command} failed (${result.signal ?? result.status})`);
  }
}

export function inShell(source, script, args) {
  run("nix", [
    "develop", source, "--command", "bun",
    resolve(project, "scripts", script), "--inside", ...args,
  ]);
}

export function report(error) {
  console.error(error.message);
  process.exitCode = 1;
}
