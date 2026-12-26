import type { TackInput, TackLock, TackLockEntry, TackView } from "$/tack";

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
      return `github:${entry.owner ?? ""}/${entry.repo ?? ""}`;
    case "gitlab":
      return `gitlab:${entry.owner ?? ""}/${entry.repo ?? ""}`;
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
