# File icons

A directory listing's entries (`Entries`, `src/components/project-files.tsx`) show Catppuccin's VS Code file icons (MIT) through `FileIcon` (`src/components/file-icon.tsx`).

- **Picking:** as VS Code picks: a file's whole name, then each extension from the longest (`d.ts` before `ts`); a dotfile's name is its extension (`.envrc` → `envrc`). An executable that neither names gets the shell icon, anything else the plain file. Directories get `_folder`, symlinks `symlink`, submodules `folder_git`; a conflict keeps the HugeIcons merge glyph in `text-conflict`, since it marks a state, not a type.
- **Data:** `src/components/file-icons.generated.ts` holds every icon a name or extension reaches (about 390), the name and extension tables, and Catppuccin's license. `node scripts/catppuccin-icons.mjs` writes it from the commit the script pins: bump `COMMIT` and rerun it to update. Don't edit the file.
- **Safety:** the page inlines each icon's markup, so the script rejects scripts, styles, and event handlers, and prefixes each icon's internal ids (masks, clip paths) with its name, so two icons on one page keep their own.
- **Size:** `Entries` is a server component, so the table (about 280 KB) stays in the server bundle; only the markup of the icons a page shows reaches the browser.
- **Colors:** the `--file-icon-*` tokens of `src/styles/dogwoman.css`, one per Catppuccin palette slot (`text`, `overlay1`, and the 14 accents). Each accent keeps the hue of Catppuccin Latte (light) or Mocha (dark) at Dogwoman's lightness and chroma, 3:1 or better on the card; `text` is `--muted-foreground`. An icon in a new slot makes the script fail until the slot has a token.
