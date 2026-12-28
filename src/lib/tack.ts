import type { TackInput, TackLockEntry, TackView } from "$/tack";
import { hostSuffix, safeRev, upstreamUrls } from "@/lib/flake";

/** A Tack input, combining its declaration in `.tack/pins.toml` with its entry in `.tack/pins.lock.json`. */
export type TackPin = {
  name: string;
  declared: TackInput | undefined;
  locked: TackLockEntry | undefined;
  declaredUrl: string | undefined;
};

/** All Tack inputs: declared inputs first, then any extra entries present only in `pins.lock.json`. */
export function tackInputs(tack: TackView): TackPin[] {
  const declared = new Map((tack.config?.inputs ?? []).map((input) => [input.name, input]));
  const locked = new Map((tack.lock?.entries ?? []).map((entry) => [entry.name, entry]));
  const declaredUrls = new Map((tack.lock?.declared ?? []).map((item) => [item.key, item.value]));
  const names = new Set<string>([...declared.keys(), ...locked.keys()]);
  return [...names].map((name) => ({
    name,
    declared: declared.get(name),
    locked: locked.get(name),
    declaredUrl: declaredUrls.get(name),
  }));
}

/** A locked Tack entry formatted as a compact URL-like label. */
function tackRefLabel(entry: TackLockEntry): string {
  const attr = (key: string) => entry.attrs.find((item) => item.key === key)?.value ?? "";
  switch (entry.kind) {
    case "github":
    case "gitlab":
    case "sourcehut":
      return `${entry.kind}:${entry.owner ?? ""}/${entry.repo ?? ""}${hostSuffix(entry.kind, entry.host)}`;
    case "indirect":
      return attr("id") || "indirect";
    case "path":
      return `path:${attr("path")}`;
    default:
      return entry.url ?? entry.kind ?? "";
  }
}

/** Human-readable source label for a Tack input without evaluating Nix. */
export function tackSourceLabel({ declared, locked, declaredUrl }: TackPin): string {
  if (declared?.topFollows != null) return `follows ${declared.topFollows}`;
  if (declared?.url != null) return declared.url;
  if (declaredUrl != null) return declaredUrl;
  if (locked) return tackRefLabel(locked);
  return "—";
}

/** The pages of the repository and the commit of a locked entry, as `upstreamUrls`, also for a channel of nixpkgs. */
export function tackUpstreamUrls(entry: TackLockEntry | undefined): { repoUrl: string | null; revUrl: string | null } {
  if (entry?.kind !== "tarball" || !/^https:\/\/(releases\.nixos\.org\/nixpkgs\/|channels\.nixos\.org\/nixpkgs)/.test(entry.url ?? "")) {
    return upstreamUrls(entry, entry?.host);
  }
  const repoUrl = "https://github.com/NixOS/nixpkgs";
  const rev = safeRev(entry.rev);
  return { repoUrl, revUrl: rev && `${repoUrl}/tree/${rev}` };
}
