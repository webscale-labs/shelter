import * as React from "react";

/**
 * What the search controls of a shell read: how to open its palette, and the placeholder of the
 * search area.
 *
 * It lives apart from `command-palette.tsx` for the Vite development server. After a hot update of
 * that file, a page loads it twice: its client references name the module without the HMR
 * timestamp, and the imports of the shells with it (Treat Q16). No server file references this
 * module, so both copies import it at one URL and share one context.
 */
export const PaletteContext = React.createContext<{ open: () => void; placeholder: string } | null>(null);
