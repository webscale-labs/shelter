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
