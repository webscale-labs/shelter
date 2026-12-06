import { AppProviders } from "@/components/app-providers";
import { withSiteShell } from "@/components/shell/site-page";
import type { SiteSection } from "@/components/shell/site-shell";
import { isProjectRoute } from "@/lib/project-route";

import type { LayoutProps } from "./$types";

import "./layout.css";

const THEME_INIT_SCRIPT = `(function(){try{var t=localStorage.getItem("dogwoman-theme");document.documentElement.dataset.theme=t==="light"||t==="dark"?t:matchMedia("(prefers-color-scheme: dark)").matches?"dark":"light";}catch(e){}})();`;

/** The site section of each route of the site shell that has one. */
const SITE_SECTIONS: Partial<Record<string, SiteSection>> = {
  "/": "projects",
};

/**
 * The document, and the shell that suits the route. Project pages render their own shell in
 * `[owner]/[project]/layout.tsx`, the sign-in page none, and every other page gets the site shell here,
 * which stays mounted while the site pages change. Reading the viewer needs a session, so it
 * sends a signed-out visitor to `/sign-in`.
 *
 * Keep `loading.tsx` out of this directory: a loading boundary here would remount the project
 * layout whenever the project page changes, and the section nav would lose its slide.
 */
export default async function Layout({ request, children }: LayoutProps) {
  // Signing in has no header, and project pages render their own shell.
  const page =
    isProjectRoute(request.routeId) || request.routeId === "/sign-in"
      ? children
      : await withSiteShell((request.routeId !== null && SITE_SECTIONS[request.routeId]) || null, children);

  return (
    <html lang="en" suppressHydrationWarning>
      <head>
        <meta charSet="utf-8" />
        <meta name="viewport" content="width=device-width, initial-scale=1" />
        <title>Shelter</title>
        <script dangerouslySetInnerHTML={{ __html: THEME_INIT_SCRIPT }} />
      </head>
      <body className="min-h-dvh">
        <AppProviders>{page}</AppProviders>
      </body>
    </html>
  );
}
