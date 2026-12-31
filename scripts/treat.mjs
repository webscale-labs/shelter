import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { inShell, json, local, project, report, run } from "./local.mjs";

// `treat dev` starts the server without arguments, so `dev` hands the server's own options to it
// as the environment variables that each one also reads (`Cli` in src/main.rs). `--listen` is
// not among them: `treat dev` gives the server its address, and `--address` sets the browser's.
const SERVER_OPTIONS = {
  "--data": "SHELTER_DATA",
  "--s3-bucket": "SHELTER_S3_BUCKET",
  "--s3-endpoint": "SHELTER_S3_ENDPOINT",
  "--s3-region": "SHELTER_S3_REGION",
  "--s3-access-key": "AWS_ACCESS_KEY_ID",
  "--s3-secret-key": "AWS_SECRET_ACCESS_KEY",
  "--max-pack-mib": "SHELTER_MAX_PACK_MIB",
  "--max-inline-pack-mib": "SHELTER_MAX_INLINE_PACK_MIB",
  "--upload-quota-gib": "SHELTER_UPLOAD_QUOTA_GIB",
  "--max-index-mib": "SHELTER_MAX_INDEX_MIB",
  "--clone-cache-mib": "SHELTER_CLONE_CACHE_MIB",
  "--project-idle-secs": "SHELTER_PROJECT_IDLE_SECS",
  "--compact-min-packs": "SHELTER_COMPACT_MIN_PACKS",
  "--database-backup-minutes": "SHELTER_DATABASE_BACKUP_MINUTES",
  "--shutdown-secs": "SHELTER_SHUTDOWN_SECS",
  "--cache-mib": "SHELTER_CACHE_MIB",
  "--ci-vmm": "SHELTER_CI_VMM",
  "--ci-image": "SHELTER_CI_IMAGE",
  "--ci-cpus": "SHELTER_CI_CPUS",
  "--ci-memory-mib": "SHELTER_CI_MEMORY_MIB",
  "--ci-check-timeout-secs": "SHELTER_CI_CHECK_TIMEOUT_SECS",
  "--ci-cgroup": "SHELTER_CI_CGROUP",
  "--ci-build-cache-mib": "SHELTER_CI_BUILD_CACHE_MIB",
  "--ci-public-cache-mib": "SHELTER_CI_PUBLIC_CACHE_MIB",
  "--vuln-feed-url": "SHELTER_VULN_FEED_URL",
  "--nvd-api-key": "SHELTER_NVD_API_KEY",
  "--ci-debug-sessions": "SHELTER_CI_DEBUG_SESSIONS",
  "--ci-debug-sessions-per-user": "SHELTER_CI_DEBUG_SESSIONS_PER_USER",
  "--ci-debug-idle-secs": "SHELTER_CI_DEBUG_IDLE_SECS",
  "--ci-debug-session-secs": "SHELTER_CI_DEBUG_SESSION_SECS",
  "--ci-debug-snapshot-mib": "SHELTER_CI_DEBUG_SNAPSHOT_MIB",
  "--ci-debug-snapshot-secs": "SHELTER_CI_DEBUG_SNAPSHOT_SECS",
  "--origin": "SHELTER_ORIGIN",
  "--auth-key": "SHELTER_AUTH_KEY",
  "--github-client-id": "GITHUB_CLIENT_ID",
  "--github-client-secret": "GITHUB_CLIENT_SECRET",
  "--admin-github-logins": "SHELTER_ADMIN_GITHUB_LOGINS",
  "--trusted-proxies": "SHELTER_TRUSTED_PROXIES",
  "--sites-listen": "SHELTER_SITES_LISTEN",
  "--preview-domain": "SHELTER_PREVIEW_DOMAIN",
  "--site-domain": "SHELTER_SITE_DOMAIN",
  "--apps-memory-mib": "SHELTER_APPS_MEMORY_MIB",
  "--apps-network": "SHELTER_APPS_NETWORK",
  "--apps-data-mib": "SHELTER_APPS_DATA_MIB",
};

/** The one that is on or off, and takes no value. */
const SWITCH = "--apps-network";

/** Splits the server options, as `--name value` or `--name=value`, from the `treat dev` options. */
function splitServerOptions(args) {
  const treat = [];
  const env = {};
  for (let index = 0; index < args.length; index += 1) {
    const arg = args[index];
    const equals = arg.indexOf("=");
    const flag = equals === -1 ? arg : arg.slice(0, equals);
    const name = SERVER_OPTIONS[flag];
    if (name === undefined) {
      treat.push(arg);
      continue;
    }
    if (flag === SWITCH && equals === -1) {
      env[name] = "true";
      continue;
    }
    const value = equals === -1 ? args[(index += 1)] : arg.slice(equals + 1);
    if (value === undefined) throw new Error(`${flag} needs a value`);
    env[name] = value;
  }
  return { treat, env };
}

/**
 * Loads key/value pairs from `<project>/.env` (supporting both regular files
 * and 1Password Environments named pipes/FIFOs) without overriding variables
 * already present in `baseEnv`.
 */
function loadDotEnv(baseEnv) {
  const envPath = join(project, ".env");
  if (!existsSync(envPath)) return {};
  const loaded = {};
  const raw = readFileSync(envPath, "utf8");
  for (const rawLine of raw.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) continue;
    const stripped = line.startsWith("export ") ? line.slice(7).trim() : line;
    const eq = stripped.indexOf("=");
    if (eq <= 0) continue;
    const key = stripped.slice(0, eq).trim();
    if (!key || Object.hasOwn(baseEnv, key)) continue;
    let value = stripped.slice(eq + 1).trim();
    if (
      (value.startsWith('"') && value.endsWith('"') && value.length >= 2) ||
      (value.startsWith("'") && value.endsWith("'") && value.length >= 2)
    ) {
      const quote = value[0];
      value = value.slice(1, -1);
      if (quote === '"') {
        // In one pass: an escaped backslash may stand before one of the letters.
        const escapes = { n: "\n", r: "\r", t: "\t", '"': '"', "\\": "\\" };
        value = value.replace(/\\([nrt"\\])/g, (_, char) => escapes[char]);
      }
    }
    loaded[key] = value;
  }
  return loaded;
}

try {
  const args = process.argv.slice(2);
  const inside = args[0] === "--inside";
  if (inside) args.shift();
  if (!existsSync(join(local, "config.json"))) {
    throw new Error("Run npm run setup -- /path/to/treat-rewrite first.");
  }
  const config = json(join(local, "config.json"));
  if (!inside) {
    await inShell(config.source, "treat.mjs", args);
  } else {
    const dotEnv = args[0] === "dev" || args[0] === "start" ? loadDotEnv(process.env) : {};
    const env = {
      ...dotEnv,
      ...process.env,
      CARGO_TARGET_DIR: join(project, "target"),
      TREAT_TEST_BUN_ARTIFACT: config.artifact,
      TREAT_TEST_BUN_BUILD_FINGERPRINT: config.fingerprint,
    };
    const cli = join(local, "bin/treat");
    if (args[0] === "check") {
      await run(cli, ["gen"], { env });
      await run("bun", ["x", "--bun", "tsc", "--noEmit"], { env });
    } else if (args[0] === "start") {
      await run(join(project, "target/release/shelter-server"), args.slice(1), { env });
    } else if (args[0] === "dev") {
      // Server options given on the command line win over the environment and `.env`.
      const server = splitServerOptions(args.slice(1));
      await run(cli, ["dev", ...server.treat], { env: { ...env, ...server.env } });
    } else {
      await run(cli, args, { env });
    }
  }
} catch (error) {
  report(error);
}
