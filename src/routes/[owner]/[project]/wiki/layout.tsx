import { WikiFrame } from "@/components/wiki/wiki-frame";

import type { LayoutProps } from "./$types";

/** The pages of a wiki: the folders a reader opened in the page tree stay open from page to page. */
export default function WikiLayout({ children }: LayoutProps) {
  return <WikiFrame>{children}</WikiFrame>;
}
