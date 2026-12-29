/** `noun` for `count` of it: `plural(1, "change")` is "change", `plural(3, "change")` is "changes". */
export function plural(count: number, noun: string, nouns = `${noun}s`): string {
  return count === 1 ? noun : nouns;
}

/** The short form of a change or commit ID for dense rows: its first 8 characters. */
export function shortId(id: string): string {
  return id.slice(0, 8);
}

const COUNTS = new Intl.NumberFormat("en");

/** A number with separators between its thousands: "1,204". */
export function formatCount(count: number): string {
  return COUNTS.format(count);
}

/** A byte count in IEC units: "512 B", "3.2 KiB", "1.4 GiB". */
export function formatSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  const units = ["KiB", "MiB", "GiB"];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value.toFixed(1)} ${units[unit]}`;
}

/** How much a byte count grew: "+3.2 KiB", "−512 B", "±0 B". */
export function formatSizeDelta(bytes: number): string {
  if (bytes === 0) return "±0 B";
  return `${bytes > 0 ? "+" : "−"}${formatSize(Math.abs(bytes))}`;
}

/** A duration in seconds: "3.2s", "48s". */
export function formatSeconds(ms: number): string {
  return `${(ms / 1_000).toFixed(ms < 10_000 ? 1 : 0)}s`;
}

/** A duration that may be short: "12ms", else in seconds. */
export function formatDuration(ms: number): string {
  return ms < 1_000 ? `${ms}ms` : formatSeconds(ms);
}

/** The items of a list as typed into a field, with commas or spaces between them. */
export function splitList(text: string): string[] {
  return text.split(/[,\s]+/).filter(Boolean);
}

/** The title of a commit: the first line of its description. */
export function firstLine(commit: { readonly description: string }): string {
  return commit.description.split("\n")[0] || "(no description set)";
}

/** Who authored a commit: their name, else their email. */
export function commitAuthor(commit: { readonly author: { readonly name: string; readonly email: string } }): string {
  return commit.author.name || commit.author.email;
}

/** The first character of `name` for an avatar's fallback: a whole code point, never half a surrogate pair. */
export function initial(name: string): string {
  return Array.from(name)[0] ?? "";
}
