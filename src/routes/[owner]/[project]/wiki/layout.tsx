import { WikiFrame } from "@/components/wiki/wiki-frame";
import { WikiSearchFrame } from "@/components/wiki/wiki-search";

import type { LayoutProps } from "./$types";

/** The pages of a wiki: the folders a reader opened in the page tree stay open from page to page, and so does the search. */
export default function WikiLayout({ children }: LayoutProps) {
  return (
    <WikiFrame>
      <WikiSearchFrame>{children}</WikiSearchFrame>
    </WikiFrame>
  );
}
