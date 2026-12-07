import type { TreeEntry } from "$/reads";
import {
  FILE_EXTENSION_ICONS,
  FILE_ICONS,
  FILE_NAME_ICONS,
  FOLDER_NAME_ICONS,
  type FileIconName,
} from "@/components/file-icons.generated";
import { cn } from "@/lib/utils";

/**
 * The Catppuccin icon of the file `name`, picked as VS Code picks it: by its whole name, then by
 * each extension from the longest (`d.ts` before `ts`). A dotfile's name is its extension, so
 * `.envrc` reaches `envrc`. An executable that neither names gets the shell icon.
 */
export function fileIconName(name: string, executable: boolean): FileIconName {
  const lower = name.toLowerCase();
  const named = FILE_NAME_ICONS.get(lower);
  if (named !== undefined) return named;
  const segments = lower.split(".");
  for (let index = 1; index < segments.length; index += 1) {
    const icon = FILE_EXTENSION_ICONS.get(segments.slice(index).join("."));
    if (icon !== undefined) return icon;
  }
  return executable ? "bash" : "_file";
}

/**
 * The Catppuccin icon of the directory `name`: its folder's own (`src`, `.github`, `tests`), else
 * the plain folder; `open` picks the variant of a directory whose entries show.
 */
export function folderIconName(name: string, open = false): FileIconName {
  const icon = FOLDER_NAME_ICONS.get(name.toLowerCase()) ?? "_folder";
  return open ? (`${icon}_open` as FileIconName) : icon;
}

/**
 * The icons of the directory entry `entry`: a file's by its name, a directory's closed and open
 * one by its name, a symlink's and a submodule's by their kind. `null` for a conflict, which shows
 * the HugeIcons merge glyph instead, since it marks a state, not a type.
 */
export function entryIcons(entry: TreeEntry): { icon: FileIconName; open: FileIconName | null } | null {
  switch (entry.kind) {
    case "conflict":
      return null;
    case "file":
      return { icon: fileIconName(entry.name, entry.executable), open: null };
    case "directory":
      return { icon: folderIconName(entry.name), open: folderIconName(entry.name, true) };
    case "symlink":
      return { icon: "symlink", open: null };
    case "submodule":
      return { icon: "folder_git", open: null };
  }
}

/**
 * A Catppuccin icon, 16px by default. Its strokes take the `--file-icon-*` tokens of the theme.
 * The markup is vendored: `scripts/catppuccin-icons.mjs` rejects scripts, styles, and handlers.
 */
export function FileIcon({ icon, className }: { icon: FileIconName; className?: string }) {
  const { viewBox, body } = FILE_ICONS[icon];
  return (
    <svg
      viewBox={viewBox}
      aria-hidden="true"
      className={cn("size-4 shrink-0", className)}
      dangerouslySetInnerHTML={{ __html: body }}
    />
  );
}

/** `entry` as the file tree lists it: its name, its kind, and the names of its icons (see `entryIcons`). */
export function treeItem(entry: TreeEntry) {
  const icons = entryIcons(entry);
  return { name: entry.name, kind: entry.kind, icon: icons?.icon ?? null, open: icons?.open ?? null };
}
