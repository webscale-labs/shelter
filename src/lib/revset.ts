import type { ProjectRefs } from "$/reads";

/** The refs a revset field suggests: the project's bookmarks and tags, and its default bookmark. */
export type RevsetRefs = {
  bookmarks: readonly string[];
  tags: readonly string[];
  /** The default bookmark, which `trunk()` names. */
  trunk: string;
};

/**
 * Whether `text` is one jj symbol, such as `v0.4.1`, `main@origin`, or `feat/x`, that a range or
 * a suggestion may use as it is. A trailing `-` or `+` would be an operator, and `..` a range.
 */
export function isBareSymbol(text: string): boolean {
  return /^[\w@](?:[\w./@+-]*[\w@])?$/.test(text) && !text.includes("..");
}

/** The bookmark or tag `name` as a revset: quoted when it isn't a symbol, or would name a remote bookmark (`a@b`). */
export function refRevset(name: string): string {
  return isBareSymbol(name) && !name.includes("@") ? name : JSON.stringify(name);
}

/**
 * Whether `text` can stand on a side of a `..` range without parentheses: a bare symbol, or a
 * call without arguments such as `trunk()`.
 */
export function isRangeOperand(text: string): boolean {
  return isBareSymbol(text) || /^[A-Za-z_]\w*\(\)$/.test(text);
}

/** What a revset field suggests of `refs`: the names of its bookmarks and tags, and the default bookmark. */
export function revsetRefs(refs: ProjectRefs | null): RevsetRefs | null {
  if (!refs) return null;
  return {
    bookmarks: refs.bookmarks.map((ref) => ref.name),
    tags: refs.tags.map((ref) => ref.name),
    trunk: refs.defaultBookmark,
  };
}

/**
 * The sides of `revset` when it is one range `from..to` whose sides are each a range operand or
 * one parenthesized revset, such as `v0.4.1..trunk()` or `(trunk()-)..main`; else `null`. A
 * parenthesized side comes without its parentheses: `trunk()-`.
 */
export function rangeSides(revset: string): { from: string; to: string } | null {
  const parts = revset.split("..");
  if (parts.length !== 2) return null;
  const [from, to] = parts.map(rangeSide) as [string | null, string | null];
  return from && to ? { from, to } : null;
}

/** A side of a range: a range operand as it is, or the revset inside parentheses whose first `(` closes at the end. */
function rangeSide(text: string): string | null {
  const side = text.trim();
  if (isRangeOperand(side)) return side;
  if (side.length < 3 || !side.startsWith("(") || !side.endsWith(")")) return null;
  let depth = 0;
  for (let i = 0; i < side.length; i++) {
    if (side[i] === "(") depth++;
    else if (side[i] === ")") depth--;
    if (depth === 0 && i < side.length - 1) return null;
  }
  return depth === 0 ? side.slice(1, -1).trim() || null : null;
}
