import { expect, mock, test } from "bun:test";
import { spawnSync } from "node:child_process";

// Vite serves `$routes`; its `href` is this one.
mock.module("$routes", () => import("../node_modules/@treatjs/client/dist/href.js"));

const { nixAttrPath, nixString, outputCommand, shellWord, tomlKey, tomlString } = await import("@/lib/commands");
const { closureAttr, followsFix } = await import("@/lib/flake");
const { codeHref, resolveRepoPath } = await import("@/lib/project-route");
const { refRevset } = await import("@/lib/revset");

const HOSTILE = [
  "",
  "a'b",
  "a\\",
  "a\\'; echo pwned; '",
  "$(echo pwned)",
  "`echo pwned`",
  "~",
  "=ls",
  "*?[a]{b,c}",
  "a b\nc",
  "\x1b[201~\necho pwned\n'\\'",
  "é\u202e'x",
];

test("a shell reads a hostile name as one word", () => {
  for (const name of HOSTILE) {
    const { stdout } = spawnSync("bash", ["-c", `printf '<%s>' ${shellWord(name)}`]);
    expect(stdout.toString()).toBe(`<${name}>`);
  }
});

test("a pasted word holds no control character", () => {
  for (const name of HOSTILE) expect(shellWord(name)).not.toMatch(/[\p{Cc}\p{Cf}]/u);
});

test("each program gets output names the way it reads them", () => {
  const ref = "git+https://host/a/b.git?rev=1";
  const command = (kind: string, name: string) => outputCommand(ref, { kind, system: "x86_64-linux", name });
  expect(command("packages", "default")).toBe(`nix build '${ref}'`);
  expect(command("packages", "hello")).toBe(`nix build '${ref}#hello'`);
  expect(command("packages", "python3.11")).toBe(`nix build '${ref}#"python3.11"'`);
  expect(command("packages", "a^b#c%")).toBe(`nix build '${ref}#"a%5Eb%23c%25"'`);
  expect(command("checks", "a.b")).toBe(`nix build '${ref}#checks.x86_64-linux."a.b"'`);
  expect(command("packages", 'a"b')).toBe(`nix build --expr '(builtins.getFlake "${ref}").packages.x86_64-linux."a'\\\\'"b"'`);
  expect(command("apps", 'a"b')).toBeNull();
  expect(command("nixosConfigurations", "web.example")).toBe(`nixos-rebuild build --flake '${ref}#web.example'`);
  expect(command("homeConfigurations", "jane.doe@web")).toBe(`home-manager build --flake '${ref}#jane.doe@web'`);
  expect(command("deploy.nodes", "web")).toBe(`deploy '${ref}#web'`);
  expect(command("deploy.nodes", "web.example")).toBe(`deploy '${ref}#"web.example".'`);
  expect(command("overlays", "x")).toBeNull();
});

test("Nix and TOML keys are quoted when they have to be", () => {
  expect(nixAttrPath(["inputs", "my.proj", "3d", "in", "a-b"])).toBe('inputs."my.proj"."3d"."in".a-b');
  expect(nixString('a"${x}\\')).toBe('"a\\"\\${x}\\\\"');
  expect(nixString("a\x1b")).toBeNull();
  expect(tomlKey("my.proj")).toBe('"my.proj"');
  expect(tomlString("a\x7f\"")).toBe('"a\\u007f\\""');
});

test("a follows fix quotes the names of the lock file", () => {
  const copy = (referrer: string) => ({ nodeKey: referrer, rev: null, lastModified: null, branch: null, referrers: [referrer] });
  const fix = (...referrers: string[]) =>
    followsFix({ canonical: "x", own: [{ name: "nixpkgs", branch: null }], copies: referrers.map(copy), distinctRevs: 2 });
  expect(fix("nixpkgs", "my.dep/nixpkgs")).toBe('inputs."my.dep".inputs.nixpkgs.follows = "nixpkgs";');
  expect(fix("nixpkgs", "a\x1b/nixpkgs")).toBe("");
});

test("a repository path never has a segment that a URL refuses", () => {
  expect(resolveRepoPath("", "src/./main.c")).toBe("src/main.c");
  expect(resolveRepoPath("", "src/../lib/a.c")).toBe("lib/a.c");
  expect(resolveRepoPath("", "../a.c")).toBeNull();
  expect(resolveRepoPath("docs/a.md", "%2e%2e/b%20c.md")).toBe("b c.md");
  expect(resolveRepoPath("docs/a.md", "%2e%2e%2f%2e%2e/b.md")).toBeNull();
  expect(() => codeHref("a/b", "main", resolveRepoPath("docs/a.md", "%2e/b.md") ?? "")).not.toThrow();
});

test("a ref name stays one name in a revset", () => {
  expect(refRevset("feat/x")).toBe("feat/x");
  expect(refRevset("c++")).toBe('"c++"');
  expect(refRevset("a@b")).toBe('"a@b"');
});

test("a dev shell has a closure of its own, not that of the package with its name", () => {
  expect(closureAttr("packages", "default")).toBe("default");
  // As `record_published` in ci_automation.rs stores it.
  expect(closureAttr("devShells", "default")).toBe("devShells.default");
});
