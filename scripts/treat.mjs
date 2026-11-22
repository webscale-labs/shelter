import { join } from "node:path";
import { existsSync } from "node:fs";
import { inShell, json, local, project, report, run } from "./local.mjs";

try {
  const args = process.argv.slice(2);
  const inside = args[0] === "--inside";
  if (inside) args.shift();
  if (!existsSync(join(local, "config.json"))) {
    throw new Error("Run npm run setup -- /path/to/treat-rewrite first.");
  }
  const config = json(join(local, "config.json"));
  if (!inside) {
    inShell(config.source, "treat.mjs", args);
  } else {
    const env = {
      ...process.env,
      CARGO_TARGET_DIR: join(project, "target"),
      TREAT_TEST_BUN_ARTIFACT: config.artifact,
      TREAT_TEST_BUN_BUILD_FINGERPRINT: config.fingerprint,
    };
    const cli = join(local, "bin/treat");
    if (args[0] === "check") {
      run(cli, ["sync"], { env });
      run("bun", ["x", "--bun", "tsc", "--noEmit"], { env });
    } else if (args[0] === "start") {
      run(join(project, "target/release/shelter-server"), args.slice(1), { env });
    } else {
      run(cli, args, { env });
    }
  }
} catch (error) {
  report(error);
}
