import * as React from "react";

import type { PaletteGroup, PaletteItem } from "./command-palette";

/**
 * What the search controls of a shell read: how to open its palette (in the middle of the window,
 * or as the phone header's bar), its rows, and how to run one.
 *
 * It lives apart from `command-palette.tsx` for the Vite development server. After a hot update of
 * that file, a page loads it twice: its client references name the module without the HMR
 * timestamp, and the imports of the shells with it (Treat Q16). No server file references this
 * module, so both copies import it at one URL and share one context.
 */
export const PaletteContext = React.createContext<{
  /** Opens the palette with `text` typed. */
  open: (text?: string) => void;
  openPhone: () => void;
  run: (item: PaletteItem) => void;
  placeholder: string;
  groups: readonly PaletteGroup[];
  projectPath: string | undefined;
  /** The project has a wiki, whose pages the palette finds too. */
  hasWiki: boolean;
  /** How a project's palette ranks its rows; the default fuzzy filter elsewhere. */
  filter: ((value: string, input: string, keywords?: string[]) => number) | undefined;
  maxLength: number | undefined;
} | null>(null);
