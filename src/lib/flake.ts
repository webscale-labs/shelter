import type { FlakeLock, LockInput, LockNode, LockRef, NixInput } from "$/flake";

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

/** A flake reference as a URL-like label: `github:owner/repo/ref`, the `url`, or `path:…`. */
export function refLabel(ref: LockRef): string {
  const attr = (name: string) => ref.attrs.find((item) => item.name === name)?.value ?? "";
  const suffix = ref.refName ? `/${ref.refName}` : "";
  switch (ref.kind) {
    case "github":
    case "gitlab":
    case "sourcehut":
      return `${ref.kind}:${ref.owner}/${ref.repo}${suffix}`;
    case "indirect":
      return `${attr("id")}${suffix}`;
    case "path":
      return `path:${attr("path")}`;
    default:
      return ref.url ?? ref.kind ?? "";
  }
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
  /** Parent input paths pointing at this lock node (e.g. `fenix.nixpkgs`). */
  referrers: string[];
};

export type DuplicateFlakeInput = {
  canonical: string;
  /** Short name used by root if root also declares this repo (e.g. `nixpkgs`). */
  rootName: string | null;
  copies: DuplicateCopy[];
  distinctRevs: number;
};

function canonicalRepoKey(ref: LockRef | null | undefined): string | null {
  if (!ref) return null;
  if ((ref.kind === "github" || ref.kind === "gitlab" || ref.kind === "sourcehut") && ref.owner && ref.repo) {
    return `${ref.kind}:${ref.owner.toLowerCase()}/${ref.repo.toLowerCase()}`;
  }
  if (ref.url) {
    return ref.url.split("?")[0] ?? ref.url;
  }
  return null;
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

  // Map each lock node key -> direct parent references ("parent.inputName").
  const referrersByNode = new Map<string, string[]>();
  for (const node of lock.nodes) {
    const parentLabel = node.key === lock.root ? "root" : node.key;
    for (const input of node.inputs) {
      if (input.node) {
        const list = referrersByNode.get(input.node) ?? [];
        list.push(parentLabel === "root" ? input.name : `${parentLabel}.${input.name}`);
        referrersByNode.set(input.node, list);
      }
    }
  }

  const byCanonical = new Map<string, DuplicateCopy[]>();
  for (const node of lock.nodes) {
    if (node.key === lock.root) continue;
    const key = canonicalRepoKey(node.locked);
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

  const expand = (node: LockNode, depth: number, trail: Set<string>): InputTreeEdge[] => {
    return node.inputs.map((input) => {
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
