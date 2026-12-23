import { FontPreload, fontsource } from "@treatjs/fonts";
import { AppProviders } from "@/components/app-providers";
import { visitingViewer } from "$/viewer";
import { signInHref } from "@/components/shell/links";
import { withSiteShell } from "@/components/shell/site-page";
import type { SiteSection } from "@/components/shell/site-shell";
import { isProjectRoute } from "@/lib/project-route";

import type { LayoutProps } from "./$types";

import "./layout.css";

const inika = fontsource("@fontsource/inika", {
  weights: [400, 700],
  styles: ["normal"],
  subsets: ["latin-ext", "latin"],
  fallback: "serif",
  variable: "--shelter-font-inika",
  preload: ["latin"],
});

const robotoSlab = fontsource("@fontsource-variable/roboto-slab", {
  styles: ["normal"],
  subsets: ["cyrillic-ext", "cyrillic", "greek-ext", "greek", "vietnamese", "latin-ext", "latin"],
  fallback: "serif",
  variable: "--shelter-font-roboto-slab",
  preload: ["latin"],
});

const robotoMono = fontsource("@fontsource-variable/roboto-mono", {
  styles: ["normal"],
  subsets: ["cyrillic-ext", "cyrillic", "greek", "vietnamese", "latin-ext", "latin"],
  fallback: "monospace",
  variable: "--shelter-font-roboto-mono",
});

const THEME_INIT_SCRIPT = `(function(){try{var t=localStorage.getItem("dogwoman-theme");document.documentElement.dataset.theme=t==="light"||t==="dark"?t:matchMedia("(prefers-color-scheme: dark)").matches?"dark":"light";}catch(e){}})();`;

/** Says before the first paint whether this browser is signed in (`src/components/shell/account-store.ts`). */
const ACCOUNT_INIT_SCRIPT = `if(/(?:^|; )shelter-account=1/.test(document.cookie))document.documentElement.dataset.account="";`;

/** The site section of each route of the site shell that has one. */
const SITE_SECTIONS: Partial<Record<string, SiteSection>> = {
  "/": "projects",
  "/proposals": "proposals",
  "/issues": "issues",
};

/**
 * The document, and the shell that suits the route. Project pages render their own shell in
 * `[owner]/[project]/layout.tsx`, the sign-in page none, and every other page gets the site shell here,
 * which stays mounted while the site pages change. Of those, a visitor without an account sees the
 * home page only, and goes to `/sign-in` for the others, which leads back.
 *
 * Keep `loading.tsx` out of this directory: a loading boundary here would remount the project
 * layout whenever the project page changes, and the section nav would lose its slide.
 */
export default async function Layout({ request, response, children }: LayoutProps) {
  let page = children;
  if (!isProjectRoute(request.routeId) && request.routeId !== "/sign-in") {
    const viewer = await visitingViewer();
    if (viewer === null && request.routeId !== "/") {
      return response.redirectLocal(signInHref(request.pathname, request.searchParams));
    }
    page = await withSiteShell((request.routeId !== null && SITE_SECTIONS[request.routeId]) || null, children, viewer);
  }

  return (
    <html lang="en" className={`${inika.className} ${robotoSlab.className} ${robotoMono.className}`} suppressHydrationWarning>
      <head>
        <meta charSet="utf-8" />
        <meta name="viewport" content="width=device-width, initial-scale=1" />
        <title>Shelter</title>
        {/* Both Latin faces of the body font: the fallback face matches weight 400 alone, so bold
            text above the fold, such as the Repository State labels of the overview, would widen
            when weight 700 arrives. The display font sets the light project and site name, whose
            fallback face runs about 3.5% narrower; from `xl` the name's grid column sizes to it, so
            a late swap would push the section nav. Roboto Mono's fallback, Courier New, has its
            advance width. */}
        <FontPreload fonts={[inika, robotoSlab]} />
        <script dangerouslySetInnerHTML={{ __html: THEME_INIT_SCRIPT + ACCOUNT_INIT_SCRIPT }} />
      </head>
      <body className="min-h-dvh">
        <AppProviders>{page}</AppProviders>
      </body>
    </html>
  );
}
