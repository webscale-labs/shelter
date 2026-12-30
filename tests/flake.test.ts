import { expect, test } from "bun:test";

import type { FlakeLock, LockNode, LockRef } from "$/flake";
import { duplicateFlakeInputs, followsFix, isOptionPath } from "@/lib/flake";

const ref = (kind: string, refName: string | null): LockRef => ({
  kind,
  owner: kind === "github" ? "NixOS" : null,
  repo: kind === "github" ? "nixpkgs" : null,
  url: null,
  rev: null,
  refName,
  narHash: null,
  lastModified: null,
  attrs: [],
});
const node = (key: string, original: LockRef | null, inputs: Record<string, string>): LockNode => ({
  key,
  inputs: Object.entries(inputs).map(([name, target]) => ({ name, node: target, follows: null, target })),
  original,
  locked: original && ref("github", null),
  flake: true,
  parent: null,
});
/** A flake with its own inputs of nixpkgs on these branches, and the input `tool` with one called `nixpkgs`. */
const lock = (own: Record<string, string>, nested: LockRef): FlakeLock => ({
  version: 7,
  root: "root",
  nodes: [
    node("root", null, { ...Object.fromEntries(Object.keys(own).map((name) => [name, name])), tool: "tool" }),
    ...Object.entries(own).map(([name, branch]) => node(name, ref("github", branch), {})),
    { ...node("tool", null, { nixpkgs: "copy" }) },
    node("copy", nested, {}),
  ],
});
const fix = (own: Record<string, string>, nested: LockRef) => duplicateFlakeInputs(lock(own, nested)).map(followsFix);

test("a copy follows the flake's own input of its branch", () => {
  const both = { nixpkgs: "nixos-26.11", unstable: "nixos-unstable" };
  const line = (target: string) => [`inputs.tool.inputs.nixpkgs.follows = "${target}";`];
  expect(fix(both, ref("github", "nixos-unstable"))).toEqual(line("unstable"));
  expect(fix(both, ref("github", "nixos-26.11"))).toEqual(line("nixpkgs"));
  expect(fix(both, ref("github", "master"))).toEqual([""]);
  // One that names no branch takes the one of its name, or the only one.
  expect(fix(both, ref("indirect", null))).toEqual(line("nixpkgs"));
  expect(fix({ pkgs: "nixos-unstable" }, ref("indirect", null))).toEqual(line("pkgs"));
  expect(fix({ pkgs: "nixos-unstable" }, ref("github", "nixos-26.11"))).toEqual([""]);
});

test("only options of configurations have definitions", () => {
  const web = "nixosConfigurations.web";
  for (const path of [`${web}.config.a`, `${web}.options.a.b`, 'homeConfigurations."a@b.c".config.a']) {
    expect(isOptionPath(path)).toBe(true);
  }
  for (const path of [web, `${web}.config`, `${web}.config.`, `${web}.pkgs.a`, "packages.a.config.b", ""]) {
    expect(isOptionPath(path)).toBe(false);
  }
});
