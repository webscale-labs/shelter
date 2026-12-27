import { spawn } from "node:child_process";
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

export const project = resolve(dirname(fileURLToPath(import.meta.url)), "..");
export const local = resolve(project, ".treat-local");
export const json = (path) => JSON.parse(readFileSync(path, "utf8"));

/**
 * Runs a command to its end, also when this process is told to stop: a server takes a while to. The
 * command gets a SIGTERM from here. A terminal sends the SIGINT of Ctrl-C to the command too, and a
 * second one would end the server at once.
 */
export async function run(command, args, options = {}) {
  const child = spawn(command, args, { cwd: project, stdio: "inherit", ...options });
  const terminate = () => child.kill("SIGTERM");
  const interrupt = () => {};
  process.on("SIGTERM", terminate);
  process.on("SIGINT", interrupt);
  try {
    const [status, signal] = await new Promise((done, failed) => {
      child.on("error", failed);
      child.on("exit", (...ended) => done(ended));
    });
    if (status !== 0) throw new Error(`${command} failed (${signal ?? status})`);
  } finally {
    process.off("SIGTERM", terminate);
    process.off("SIGINT", interrupt);
  }
}

export async function inShell(source, script, args) {
  await run("nix", [
    "develop", source, "--command", "bun",
    resolve(project, "scripts", script), "--inside", ...args,
  ]);
}

export function report(error) {
  console.error(error.message);
  process.exitCode = 1;
}
