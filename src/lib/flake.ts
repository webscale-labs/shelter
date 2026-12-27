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

const DEFAULT_HOSTS = new Map([
  ["github", "github.com"],
  ["gitlab", "gitlab.com"],
  ["sourcehut", "git.sr.ht"],
]);

/** The host that a lock entry of `kind` names in place of the usual one, else `null`: its source is not what `github:owner/repo` says. */
export function otherHost(kind: string | null, host: string | null | undefined): string | null {
  return host && host.toLowerCase() !== DEFAULT_HOSTS.get(kind ?? "") ? host : null;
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

/** Clickable upstream repository and commit URLs for a locked flake reference when hosted on a known forge. */
export function upstreamRefUrls(ref: LockRef | null | undefined): {
  repoUrl: string | null;
  revUrl: string | null;
} {
  if (!ref) return { repoUrl: null, revUrl: null };
  const hostAttr = ref.attrs.find((item) => item.name === "host")?.value;
  const owner = ref.owner ?? "";
  const repo = ref.repo ?? "";
  const rev = ref.rev && SAFE_REV.test(ref.rev) ? ref.rev : null;

  if (ref.kind === "github" && SAFE_SLUG.test(owner) && SAFE_SLUG.test(repo)) {
    const host = hostAttr && SAFE_HOST.test(hostAttr) ? hostAttr : "github.com";
    const repoUrl = `https://${host}/${owner}/${repo}`;
    return { repoUrl, revUrl: rev ? `${repoUrl}/tree/${rev}` : null };
  }
  if (ref.kind === "gitlab" && SAFE_SLUG.test(owner) && SAFE_SLUG.test(repo)) {
    const host = hostAttr && SAFE_HOST.test(hostAttr) ? hostAttr : "gitlab.com";
    const repoUrl = `https://${host}/${owner}/${repo}`;
    return { repoUrl, revUrl: rev ? `${repoUrl}/-/tree/${rev}` : null };
  }
  if (ref.kind === "sourcehut" && SAFE_SLUG.test(owner) && SAFE_SLUG.test(repo)) {
    const host = hostAttr && SAFE_HOST.test(hostAttr) ? hostAttr : "git.sr.ht";
    const repoUrl = `https://${host}/${owner}/${repo}`;
    return { repoUrl, revUrl: rev ? `${repoUrl}/tree/${rev}` : null };
  }
  return { repoUrl: null, revUrl: null };
}

export type DuplicateCopy = {
  nodeKey: string;
  rev: string | null;
  lastModified: number | null;
  /** The paths of the inputs that lock this node, e.g. `fenix/nixpkgs`, without those that follow one. */
  referrers: string[];
};

export type DuplicateFlakeInput = {
  canonical: string;
  /** Short name used by root if root also declares this repo (e.g. `nixpkgs`). */
  rootName: string | null;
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
    if (!ref.url) return null;
    source = ref.url.split("?")[0] ?? ref.url;
  }
  const dir = attr("dir");
  return `${source}${dir ? `?dir=${dir}` : ""}${node.flake === false ? " (not a flake)" : ""}`;
}

/** How deep inputs may nest: a long chain would have the names of all before it in each path. */
const MAX_INPUT_DEPTH = 64;

/** The most inputs that the tree shows: one that others share is there for each of them. */
const MAX_TREE_EDGES = 2_000;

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

/**
 * The lines of flake.nix that make the copies of `duplicate` one: the flake's own input, or else the
 * one with the shortest path.
 */
export function followsFix({ rootName, copies }: DuplicateFlakeInput): string {
  const paths = copies.flatMap((copy) => copy.referrers).sort((a, b) => a.split("/").length - b.split("/").length);
  const target = rootName ?? paths[0];
  const follows = target === undefined ? null : nixString(target);
  if (follows === null) return "";
  return paths
    .filter((path) => path !== target && path.includes("/"))
    .flatMap((path) => {
      const attr = nixAttrPath([...path.split("/").flatMap((name) => ["inputs", name]), "follows"]);
      return attr === null ? [] : [`${attr} = ${follows};`];
    })
    .join("\n");
}

/**
 * Finds upstream repositories that appear as 2+ distinct lock nodes in `flake.lock` (e.g.
 * multiple copies of `nixpkgs` or `flake-utils` pulled in by transitive inputs without `follows`).
 */
export function duplicateFlakeInputs(lock: FlakeLock | null): DuplicateFlakeInput[] {
  if (!lock) return [];
  const rootNode = lock.nodes.find((node) => node.key === lock.root);
  const rootTargetToName = new Map<string, string>();
  for (const input of rootNode?.inputs ?? []) {
    if (input.target) rootTargetToName.set(input.target, input.name);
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
      lastModified: node.locked?.lastModified ?? null,
      referrers: referrersByNode.get(node.key) ?? [],
    });
    byCanonical.set(key, copies);
  }

  const duplicates: DuplicateFlakeInput[] = [];
  for (const [canonical, copies] of byCanonical.entries()) {
    if (copies.length < 2) continue;
    const revs = new Set(copies.map((c) => c.rev ?? c.nodeKey));
    const rootCopy = copies.find((c) => rootTargetToName.has(c.nodeKey));
    duplicates.push({
      canonical,
      rootName: rootCopy ? (rootTargetToName.get(rootCopy.nodeKey) ?? null) : null,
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
export function flakeInputTree(lock: FlakeLock | null, maxDepth = 4): InputTreeEdge[] {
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
      if (targetNode && followsPath === null && depth < maxDepth && !trail.has(targetNode.key)) {
        const nextTrail = new Set(trail);
        nextTrail.add(targetNode.key);
        children = expand(targetNode, depth + 1, nextTrail);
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

/** The name under which the server keeps the closure of the output `kind.<system>.name`. */
export function closureAttr(kind: string, name: string): string {
  return kind === "devShells" ? `devShells.${name}` : name;
}
