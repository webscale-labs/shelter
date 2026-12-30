import type { FlakeLock, LockInput, LockNode, LockRef, NixInput } from "$/flake";
import { nixAttrPath, nixString } from "@/lib/commands";

/** An input of a flake, as flake.nix declares it and as the root node of flake.lock locks it. */
export type FlakeInput = {
  name: string;
  declared: NixInput | undefined;
  locked: LockInput | undefined;
  /** The lock node the input resolves to itself, when it does not follow another input. */
  node: LockNode | undefined;
  /** The lock node of the input it follows, when it does. */
  followed: LockNode | undefined;
};

/** The flake's inputs: those flake.nix declares, in its order, then those only flake.lock has. */
export function flakeInputs(declared: NixInput[], lock: FlakeLock | null): FlakeInput[] {
  const nodes = new Map(lock?.nodes.map((node) => [node.key, node]));
  // A flake can have tens of thousands of inputs, so none is searched for in a list.
  const declarations = firstByName(declared);
  const locks = firstByName((lock && nodes.get(lock.root)?.inputs) ?? []);
  const names = declared.map((input) => input.name);
  for (const name of locks.keys()) if (!declarations.has(name)) names.push(name);
  return names.map((name) => {
    const locked = locks.get(name);
    const target = locked?.target == null ? undefined : nodes.get(locked.target);
    return {
      name,
      declared: declarations.get(name),
      locked,
      node: locked?.node != null ? target : undefined,
      followed: locked?.follows != null ? target : undefined,
    };
  });
}

function firstByName<T extends { name: string }>(items: T[]): Map<string, T> {
  const first = new Map<string, T>();
  for (const item of items) if (!first.has(item.name)) first.set(item.name, item);
  return first;
}

/** The usual host of each kind of forge, and where its pages have the tree of a commit. */
const FORGES = new Map([
  ["github", { host: "github.com", tree: "tree" }],
  ["gitlab", { host: "gitlab.com", tree: "-/tree" }],
  ["sourcehut", { host: "git.sr.ht", tree: "tree" }],
]);

/** The host that a lock entry of `kind` names in place of the usual one, else `null`: its source is not what `github:owner/repo` says. */
export function otherHost(kind: string | null, host: string | null | undefined): string | null {
  return host && host.toLowerCase() !== FORGES.get(kind ?? "")?.host ? host : null;
}

/** A flake reference as a URL-like label: `github:owner/repo/ref`, the `url`, or `path:…`. */
export function refLabel(ref: LockRef): string {
  const attr = (name: string) => ref.attrs.find((item) => item.name === name)?.value ?? "";
  const suffix = ref.refName ? `/${ref.refName}` : "";
  switch (ref.kind) {
    case "github":
    case "gitlab":
    case "sourcehut":
      return `${ref.kind}:${ref.owner}/${ref.repo}${suffix}${hostSuffix(ref.kind, attr("host"))}`;
    case "indirect":
      return `${attr("id")}${suffix}`;
    case "path":
      return `path:${attr("path")}`;
    default:
      return ref.url ?? ref.kind ?? "";
  }
}

/** `?host=…`, as a flake reference has it, for a host that isn't the usual one of `kind`. */
export function hostSuffix(kind: string | null, host: string | null | undefined): string {
  const other = otherHost(kind, host);
  return other === null ? "" : `?host=${other}`;
}

const SAFE_HOST = /^[A-Za-z0-9.-]{1,200}$/;
const SAFE_SLUG = /^[A-Za-z0-9._-]{1,100}$/;
const SAFE_REV = /^[0-9a-fA-F]{7,64}$/;

/** The commit of a lock entry, if it can stand in a URL. */
export function safeRev(rev: string | null | undefined): string | null {
  return rev && SAFE_REV.test(rev) ? rev : null;
}

/** The pages of the repository and of the commit that a lock entry names, on a known kind of forge. */
export function upstreamUrls(
  ref: Pick<LockRef, "kind" | "owner" | "repo" | "rev"> | null | undefined,
  host: string | null | undefined,
): { repoUrl: string | null; revUrl: string | null } {
  const forge = FORGES.get(ref?.kind ?? "");
  const owner = ref?.owner ?? "";
  const repo = ref?.repo ?? "";
  if (!forge || !SAFE_SLUG.test(owner) || !SAFE_SLUG.test(repo)) return { repoUrl: null, revUrl: null };
  const repoUrl = `https://${host && SAFE_HOST.test(host) ? host : forge.host}/${owner}/${repo}`;
  const rev = safeRev(ref?.rev);
  return { repoUrl, revUrl: rev && `${repoUrl}/${forge.tree}/${rev}` };
}

type DuplicateCopy = {
  nodeKey: string;
  rev: string | null;
  /** The branch, tag, or commit that its flake asks for, if any. */
  branch: string | null;
  /** The paths of the inputs that lock this node, e.g. `fenix/nixpkgs`, without those that follow one. */
  referrers: string[];
};

/** An input that the flake itself declares. */
type OwnInput = { name: string; branch: string | null };

export type DuplicateFlakeInput = {
  canonical: string;
  /** The flake's own inputs of this repository, e.g. `nixpkgs` and `nixpkgs-unstable`. */
  own: OwnInput[];
  copies: DuplicateCopy[];
  distinctRevs: number;
};

/**
 * What two lock nodes have in common if one can stand in for the other: the repository, the
 * directory in it, and whether it is used as a flake. The server's cleanup (`input_identity` in
 * `nix_ecosystem.rs`) goes by the same.
 */
function canonicalRepoKey(node: LockNode): string | null {
  const ref = node.locked;
  if (!ref) return null;
  const attr = (name: string) => ref.attrs.find((item) => item.name === name)?.value;
  let source: string;
  if (ref.kind === "github" || ref.kind === "gitlab" || ref.kind === "sourcehut") {
    if (!ref.owner || !ref.repo) return null;
    const host = attr("host");
    source = `${ref.kind}:${host ? `${host}/` : ""}${ref.owner.toLowerCase()}/${ref.repo.toLowerCase()}`;
  } else {
    // The locked URL of a channel's or a forge's tarball is another one for each revision.
    const asked = ref.kind === "tarball" && node.original?.kind === "tarball" ? node.original.url : null;
    const url = asked ?? ref.url;
    if (!url) return null;
    source = url.split("?")[0] ?? url;
  }
  const dir = attr("dir");
  return `${source}${dir ? `?dir=${dir}` : ""}${node.flake === false ? " (not a flake)" : ""}`;
}

/** How deep inputs may nest: a long chain would have the names of all before it in each path. */
const MAX_INPUT_DEPTH = 64;

/** The most inputs that the tree shows, and how deep it goes: one that others share is there for each of them. */
const MAX_TREE_EDGES = 2_000;
const MAX_TREE_DEPTH = 4;

/** The shortest input path to each lock node that the root needs. */
function inputPaths(lock: FlakeLock): Map<string, string[]> {
  const nodes = new Map(lock.nodes.map((node) => [node.key, node]));
  const paths = new Map<string, string[]>([[lock.root, []]]);
  // A map iterates over what is added meanwhile, so this goes breadth first.
  for (const [key, path] of paths) {
    for (const input of nodes.get(key)?.inputs ?? []) {
      if (input.node && path.length < MAX_INPUT_DEPTH && !paths.has(input.node)) paths.set(input.node, [...path, input.name]);
    }
  }
  return paths;
}

/** The branch, tag, or commit that `node` was declared with; `null` for the default one. */
function askedBranch(node: LockNode): string | null {
  const name = node.original?.rev ?? node.original?.refName ?? null;
  return name === null ? null : name.replace(/^refs\/heads\//, "");
}

/**
 * Which of `inputs`, all of one repository, an input called `name` can follow: one of the same branch.
 * An input that asks for no branch can follow the only one of another. The server's cleanup
 * (`follow_target` in `nix_ecosystem.rs`) goes by the same.
 */
function followTarget(inputs: OwnInput[], branch: string | null, name: string | undefined): string | undefined {
  const same = inputs.filter((input) => input.branch === branch);
  const found = same.find((input) => input.name === name) ?? same[0];
  if (found || branch !== null) return found?.name;
  return (inputs.length === 1 ? inputs[0] : inputs.find((input) => input.name === name))?.name;
}

/**
 * The lines of flake.nix that make the copies of `duplicate` fewer: they follow the flake's own input
 * of their branch, or, if it has none of the repository, the copy of their branch with the shortest path.
 */
export function followsFix({ own, copies }: DuplicateFlakeInput): string {
  const nested = copies
    .flatMap(({ branch, referrers }) => referrers.map((path) => ({ branch, path, names: path.split("/") })))
    .sort((a, b) => a.names.length - b.names.length);
  return nested
    .flatMap(({ branch, path, names }) => {
      const target =
        own.length > 0
          ? followTarget(own, branch, names.at(-1))
          : nested.find((copy) => branch === null || copy.branch === branch)?.path;
      if (target === undefined || target === path || names.length < 2) return [];
      const attr = nixAttrPath([...names.flatMap((name) => ["inputs", name]), "follows"]);
      const follows = nixString(target);
      return attr === null || follows === null ? [] : [`${attr} = ${follows};`];
    })
    .join("\n");
}

/**
 * Finds upstream repositories that appear as 2+ distinct lock nodes in `flake.lock` (e.g.
 * multiple copies of `nixpkgs` or `flake-utils` pulled in by transitive inputs without `follows`).
 */
export function duplicateFlakeInputs(lock: FlakeLock | null): DuplicateFlakeInput[] {
  if (!lock) return [];
  const nodes = new Map(lock.nodes.map((node) => [node.key, node]));
  const own = new Map<string, OwnInput[]>();
  for (const input of nodes.get(lock.root)?.inputs ?? []) {
    const node = input.node ? nodes.get(input.node) : undefined;
    const key = node && canonicalRepoKey(node);
    if (key) own.set(key, [...(own.get(key) ?? []), { name: input.name, branch: askedBranch(node) }]);
  }

  const paths = inputPaths(lock);
  const referrersByNode = new Map<string, string[]>();
  for (const node of lock.nodes) {
    const parent = paths.get(node.key);
    if (parent === undefined) continue;
    for (const input of node.inputs) {
      if (!input.node) continue;
      const list = referrersByNode.get(input.node) ?? [];
      list.push([...parent, input.name].join("/"));
      referrersByNode.set(input.node, list);
    }
  }

  const byCanonical = new Map<string, DuplicateCopy[]>();
  for (const node of lock.nodes) {
    if (node.key === lock.root) continue;
    const key = canonicalRepoKey(node);
    if (!key) continue;
    const copies = byCanonical.get(key) ?? [];
    copies.push({
      nodeKey: node.key,
      rev: node.locked?.rev ?? null,
      branch: askedBranch(node),
      referrers: referrersByNode.get(node.key) ?? [],
    });
    byCanonical.set(key, copies);
  }

  const duplicates: DuplicateFlakeInput[] = [];
  for (const [canonical, copies] of byCanonical.entries()) {
    if (copies.length < 2) continue;
    const revs = new Set(copies.map((c) => c.rev ?? c.nodeKey));
    duplicates.push({
      canonical,
      own: own.get(canonical) ?? [],
      copies: copies.sort((a, b) => a.nodeKey.localeCompare(b.nodeKey)),
      distinctRevs: revs.size,
    });
  }
  return duplicates.sort((a, b) => b.copies.length - a.copies.length || a.canonical.localeCompare(b.canonical));
}

export type InputTreeEdge = {
  name: string;
  targetKey: string | null;
  followsPath: string[] | null;
  node: LockNode | null;
  children: InputTreeEdge[];
};

/** Builds a cycle-safe tree of direct and transitive flake inputs rooted at `lock.root`. */
export function flakeInputTree(lock: FlakeLock | null): InputTreeEdge[] {
  if (!lock) return [];
  const byKey = new Map(lock.nodes.map((node) => [node.key, node]));
  const root = byKey.get(lock.root);
  if (!root) return [];

  let left = MAX_TREE_EDGES;
  const expand = (node: LockNode, depth: number, trail: Set<string>): InputTreeEdge[] => {
    const inputs = node.inputs.slice(0, left);
    left -= inputs.length;
    return inputs.map((input) => {
      const targetKey = input.target ?? input.node ?? null;
      const targetNode = targetKey ? (byKey.get(targetKey) ?? null) : null;
      const followsPath = input.follows ?? null;
      let children: InputTreeEdge[] = [];
      if (targetNode && followsPath === null && depth < MAX_TREE_DEPTH && !trail.has(targetNode.key)) {
        children = expand(targetNode, depth + 1, new Set(trail).add(targetNode.key));
      }
      return {
        name: input.name,
        targetKey,
        followsPath,
        node: targetNode,
        children,
      };
    });
  };

  return expand(root, 0, new Set([root.key]));
}

/** The attribute path of an evaluated output, such as `packages.x86_64-linux.default`. */
export function outputPath({ kind, system, name }: { kind: string; system: string | null; name: string }): string {
  return system ? `${kind}.${system}.${name}` : `${kind}.${name}`;
}

/** The name under which the server keeps the closure of the output `kind.<system>.name`. */
export function closureAttr(kind: string, name: string): string {
  return kind === "devShells" ? `devShells.${name}` : name;
}

/** Whether the attribute path `path` is one of a NixOS or Home Manager option, whose definitions can be shown. */
export function isOptionPath(path: string): boolean {
  return /^(nixos|home)Configurations\.("[^"]+"|[^".]+)\.(config|options)\../.test(path);
}

/** The function of `lib` that gives a definition the priority `priority`, as people write it. */
export function priorityLabel(priority: number | null): string {
  switch (priority) {
    case null:
      return "unknown priority";
    case 50:
      return "mkForce";
    case 100:
      return "normal";
    case 1000:
      return "mkDefault";
    default:
      return `mkOverride ${priority}`;
  }
}
