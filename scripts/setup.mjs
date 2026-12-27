import {
  copyFileSync, existsSync, mkdirSync, readFileSync, realpathSync,
  renameSync, symlinkSync, unlinkSync, writeFileSync,
} from "node:fs";
import { createHash } from "node:crypto";
import { join, resolve } from "node:path";
import { spawnSync } from "node:child_process";
import { inShell, json, local, project, report, run } from "./local.mjs";

try {
  const args = process.argv.slice(2);
  const inside = args[0] === "--inside";
  if (inside) args.shift();
  if (args.length !== 1) {
    throw new Error("Usage: npm run setup -- /path/to/treat-rewrite");
  }
  const source = realpathSync(resolve(args[0]));
  for (const file of ["versions.toml", "flake.nix", "crates/treat-rs/Cargo.toml"]) {
    if (!existsSync(join(source, file))) {
      throw new Error(`${source} is not a treat-rewrite checkout (missing ${file})`);
    }
  }
  if (!inside) {
    await inShell(source, "setup.mjs", [source]);
  } else {
    await setup(source);
  }
} catch (error) {
  report(error);
}

async function setup(source) {
  // Bun parses the checkout's TOML; no separately maintained frontend/version pins.
  const versions = Bun.TOML.parse(readFileSync(join(source, "versions.toml"), "utf8"));
  const workspace = Bun.TOML.parse(readFileSync(join(source, "Cargo.toml"), "utf8"));
  const manifest = Bun.TOML.parse(readFileSync(join(project, "Cargo.toml"), "utf8"));
  const version = workspace.workspace.package.version;
  for (const dependency of [manifest.dependencies.treat, manifest["build-dependencies"]["treat-build"]]) {
    if (dependency.version !== `=${version}`) {
      throw new Error(`Update Shelter's Treat dependency versions in Cargo.toml to =${version}, then rerun setup.`);
    }
  }
  if (Bun.version !== versions.bun.bootstrap_version) {
    throw new Error(`The checkout requires Bun ${versions.bun.bootstrap_version}; got ${Bun.version}.`);
  }
  mkdirSync(local, { recursive: true });
  const artifactName = process.platform === "darwin"
    ? "libtreat_runtime_bun.dylib" : "libtreat_runtime_bun.so";
  const published = join(source, "target/bun", artifactName);
  const fingerprintFile = join(source, "target/bun/libtreat_runtime_bun.fingerprint");
  // This gate checks current ABI/bridge inputs, reuses a matching library, and publishes
  // the matching bridge digest. Existence alone cannot establish ABI safety.
  console.log("Verifying the checkout's embedded runtime (the first build can be large).");
  await run("cargo", ["run", "--locked", "-p", "xtask", "--", "artifact", "verify"], { cwd: source });
  const fingerprint = readFileSync(fingerprintFile, "utf8").trim();
  if (!/^[0-9a-f]{64}$/.test(fingerprint)) throw new Error("Invalid published runtime fingerprint");

  await run("bun", ["install", "--frozen-lockfile"], { cwd: source });
  await run("cargo", ["build", "--locked", "-p", "treat-cli", "--bin", "treat"], { cwd: source });
  const metadata = spawnSync("cargo", ["metadata", "--no-deps", "--format-version", "1"], {
    cwd: source, encoding: "utf8",
  });
  if (metadata.status !== 0) throw new Error(metadata.stderr || "cargo metadata failed");
  const target = JSON.parse(metadata.stdout).target_directory;
  mkdirSync(join(local, "bin"), { recursive: true });
  mkdirSync(join(local, "lib"), { recursive: true });
  // Rename rather than truncate an executable or library an old process may still map.
  for (const [from, to] of [
    [join(target, "debug/treat"), join(local, "bin/treat")],
    [published, join(local, "lib", artifactName)],
  ]) {
    copyFileSync(from, `${to}.tmp`);
    renameSync(`${to}.tmp`, to);
  }

  // The stable relative Cargo paths survive a move to another machine.
  const link = join(local, "source");
  try { unlinkSync(link); } catch (error) { if (error.code !== "ENOENT") throw error; }
  symlinkSync(source, link, "dir");
  copyFileSync(join(source, "rust-toolchain.toml"), join(project, "rust-toolchain.toml"));

  const pkg = json(join(project, "package.json"));
  const vite = json(join(source, "packages/vite/package.json"));
  pkg.packageManager = `bun@${Bun.version}`;
  pkg.dependencies ??= {};
  pkg.devDependencies ??= {};
  pkg.overrides ??= {};
  // Pin both direct dependencies and any transitive copies to Treat's peer pins.
  Object.assign(pkg.dependencies, vite.peerDependencies);
  Object.assign(pkg.overrides, vite.peerDependencies);
  for (const name of ["typescript", "@types/react", "@types/react-dom"]) {
    pkg.devDependencies[name] = vite.devDependencies[name];
  }
  pkg.devDependencies.typescript = versions.frontend.typescript;

  const packages = join(local, "packages");
  mkdirSync(packages, { recursive: true });
  for (const name of ["schema", "client", "react", "stream", "vite", "fonts", "reactive"]) {
    const directory = join(source, "packages", name);
    const packageFile = json(join(directory, "package.json"));
    if (packageFile.version !== version) throw new Error(`${packageFile.name} is not ${version}`);
    const temporary = join(packages, `${name}.tmp.tgz`);
    await run("bun", ["pm", "pack", "--filename", temporary], { cwd: directory });
    const digest = createHash("sha256").update(readFileSync(temporary)).digest("hex");
    const filename = `treatjs-${name}-${version}-${digest}.tgz`;
    renameSync(temporary, join(packages, filename));
    const specifier = `file:.treat-local/packages/${filename}`;
    pkg.dependencies[packageFile.name] = specifier;
    // Transitive Treat packages must come from this checkout too.
    pkg.overrides[packageFile.name] = specifier;
  }
  writeFileSync(join(project, "package.json"), `${JSON.stringify(pkg, null, 2)}\n`);
  await run("bun", ["install"]);
  writeFileSync(join(local, "config.json"), `${JSON.stringify({
    source, fingerprint, artifact: join(local, "lib", artifactName),
  }, null, 2)}\n`);
  // For a systemd unit that starts the server itself (docs/operations.md, "Running under systemd").
  writeFileSync(join(local, "server.env"), [
    `TREAT_TEST_BUN_ARTIFACT=${join(local, "lib", artifactName)}`,
    `TREAT_TEST_BUN_BUILD_FINGERPRINT=${fingerprint}`,
    "",
  ].join("\n"));
  await run("bun", [join(project, "scripts/treat.mjs"), "--inside", "gen"]);
  console.log("\nShelter is ready. Run npm run dev (http://127.0.0.1:3000).");
}
