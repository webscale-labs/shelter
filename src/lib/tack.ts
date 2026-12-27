import type { TackInput, TackLock, TackLockEntry, TackView } from "$/tack";
import { hostSuffix } from "@/lib/flake";

/** A Tack input, combining its declaration in `.tack/pins.toml` with its entry in `.tack/pins.lock.json`. */
export type TackPin = {
  name: string;
  declared: TackInput | undefined;
  locked: TackLockEntry | undefined;
  declaredUrl: string | undefined;
};

/** All Tack inputs: declared inputs first, then any extra entries present only in `pins.lock.json`. */
export function tackInputs(tack: TackView | null): TackPin[] {
  if (tack === null) return [];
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
export function tackRefLabel(entry: TackLockEntry): string {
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

/** Latest `lastModified` (seconds since epoch) across all entries of `.tack/pins.lock.json`. */
export function latestTackTimestamp(lock: TackLock | null): number | null {
  let latest: number | null = null;
  for (const entry of lock?.entries ?? []) {
    const value = entry.lastModified ?? null;
    if (value !== null && (latest === null || value > latest)) latest = value;
  }
  return latest;
}

const SAFE_HOST = /^[A-Za-z0-9.-]{1,200}$/;
const SAFE_SLUG = /^[A-Za-z0-9._-]{1,100}$/;
const SAFE_REV = /^[0-9a-fA-F]{7,64}$/;

/** Clickable upstream repository and commit URLs for a locked Tack entry. */
export function tackUpstreamUrls(entry: TackLockEntry | undefined): {
  repoUrl: string | null;
  revUrl: string | null;
} {
  if (!entry) return { repoUrl: null, revUrl: null };
  const owner = entry.owner ?? "";
  const repo = entry.repo ?? "";
  const rev = entry.rev && SAFE_REV.test(entry.rev) ? entry.rev : null;

  if (entry.kind === "github" && SAFE_SLUG.test(owner) && SAFE_SLUG.test(repo)) {
    const host = entry.host && SAFE_HOST.test(entry.host) ? entry.host : "github.com";
    const repoUrl = `https://${host}/${owner}/${repo}`;
    return { repoUrl, revUrl: rev ? `${repoUrl}/tree/${rev}` : null };
  }
  if (entry.kind === "gitlab" && SAFE_SLUG.test(owner) && SAFE_SLUG.test(repo)) {
    const host = entry.host && SAFE_HOST.test(entry.host) ? entry.host : "gitlab.com";
    const repoUrl = `https://${host}/${owner}/${repo}`;
    return { repoUrl, revUrl: rev ? `${repoUrl}/-/tree/${rev}` : null };
  }
  if (entry.kind === "sourcehut" && SAFE_SLUG.test(owner) && SAFE_SLUG.test(repo)) {
    const host = entry.host && SAFE_HOST.test(entry.host) ? entry.host : "git.sr.ht";
    const repoUrl = `https://${host}/${owner}/${repo}`;
    return { repoUrl, revUrl: rev ? `${repoUrl}/tree/${rev}` : null };
  }
  if (
    entry.kind === "tarball" &&
    entry.url &&
    (entry.url.startsWith("https://releases.nixos.org/nixpkgs/") ||
      entry.url.startsWith("https://channels.nixos.org/nixpkgs"))
  ) {
    return {
      repoUrl: "https://github.com/NixOS/nixpkgs",
      revUrl: rev ? `https://github.com/NixOS/nixpkgs/tree/${rev}` : null,
    };
  }
  return { repoUrl: null, revUrl: null };
}

export type TackPinDiagnostic = {
  unlocked: boolean;
  frozenMismatch: boolean;
};

/** Checks whether a Tack pin is declared without a lock entry or drifted from its frozen commit. */
export function tackPinDiagnostic(pin: TackPin): TackPinDiagnostic {
  const unlocked =
    pin.declared !== undefined && pin.declared.topFollows === null && pin.locked === undefined;
  const frozen = pin.declared?.frozen ?? null;
  const frozenMismatch =
    frozen !== null &&
    frozen !== "true" &&
    pin.locked?.rev !== null &&
    pin.locked?.rev !== undefined &&
    !pin.locked.rev.startsWith(frozen);
  return { unlocked, frozenMismatch };
}
