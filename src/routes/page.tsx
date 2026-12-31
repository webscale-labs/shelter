import { visitorUser } from "$/auth";
import { projectInvites } from "$/collaborators";
import { type Overview, overview } from "$/overview";
import { allProjects } from "$/projects";
import { href } from "$routes";
import { ProjectInvites } from "@/components/project-invites";
import { ProjectList } from "@/components/project-list";
import { SearchArea } from "@/components/shell/command-palette";
import { siteLinks } from "@/components/shell/links";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { Snippet } from "@/components/ui/snippet";
import { ThemeSwitcher } from "@/components/ui/theme-switcher";

import type { PageProps } from "./$types";

export default async function Home({ request }: PageProps) {
  const visiting = (await visitorUser()) === null;
  const [server, projects, invites] = await Promise.all([visiting ? null : overview(), allProjects(), visiting ? [] : projectInvites()]);
  const query = (request.searchParams.get("q") ?? "").trim();
  const needle = query.toLowerCase();
  const shown = needle
    ? projects.filter((project) => [project.path, project.description].some((text) => text.toLowerCase().includes(needle)))
    : projects;

  return (
    <>
      <SearchArea list={{ noun: "projects", base: siteLinks.home, value: query, fields: {}, placeholder: "Filter projects by name or description…", maxLength: 128 }} />

      <div className="flex flex-col items-start gap-4 lg:flex-row">
        <section className="flex w-full min-w-0 flex-1 flex-col gap-3">
          {server && <ServerNotices server={server} />}
          <ProjectInvites invites={invites} />
          <ProjectList projects={shown} query={query} visiting={visiting} />
        </section>

        {server && <aside className="flex w-full shrink-0 flex-col gap-3 lg:w-[300px]">
          <Card size="sm" className="gap-2.5 p-3.5">
            <CardHeader className="p-0">
              <CardTitle>Start something</CardTitle>
            </CardHeader>
            <CardContent className="flex flex-col gap-2.5 p-0">
              <Snippet prompt className="w-full">
                {"shl project create <owner>/<name>"}
              </Snippet>
              <p className="text-caption text-muted-foreground">
                Or bring an existing jj repo with <code className="font-mono">shl init</code>.
              </p>
            </CardContent>
          </Card>

          <Card size="sm" className="gap-2 p-3.5">
            <CardHeader className="p-0">
              <div className="flex items-center justify-between gap-2">
                <CardTitle>Server</CardTitle>
                <ThemeSwitcher />
              </div>
            </CardHeader>
            <CardContent className="flex flex-col gap-1.5 p-0 text-caption">
              <div className="flex items-center justify-between gap-2">
                <span className="text-muted-foreground">Version</span>
                <span className="font-mono font-semibold text-foreground">v{server.version}</span>
              </div>
              <div className="flex items-center justify-between gap-2">
                <span className="text-muted-foreground">Projects</span>
                <span className="font-mono font-semibold text-foreground">{projects.length}</span>
              </div>
              <div className="flex items-center justify-between gap-2">
                <span className="text-muted-foreground">Protocol</span>
                <a
                  href={href("/api/shelter/v1/info")}
                  className="font-mono text-accent underline decoration-accent/40 underline-offset-4 hover:decoration-accent"
                >
                  /api/shelter/v1/info
                </a>
              </div>
              <p className="truncate pt-1 font-mono text-[11px] text-muted-foreground" title={server.store}>
                {server.store}
              </p>
            </CardContent>
          </Card>
        </aside>}
      </div>
    </>
  );
}

/** What the viewer has to do after a restore, and what a server admin has to look at. */
function ServerNotices({ server: { backupProblem, isHeld, paused } }: { server: Overview }) {
  return (
    <>
      {backupProblem !== null && (
        <p role="alert" className="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-caption text-destructive">
          {backupProblem} <a href={siteLinks.backups} className="font-semibold underline underline-offset-4">Backups</a>
        </p>
      )}
      {isHeld && (
        <p className="rounded-md border border-warning/40 bg-warning/10 px-3 py-2 text-caption text-foreground">
          This server was restored from a backup. Until an admin has looked, it deploys, merges and deletes nothing by
          itself.{" "}
          <a href={siteLinks.backups} className="text-accent link-underline">Look in Settings</a>
        </p>
      )}
      {paused > 0 && (
        <p className="rounded-md border border-warning/40 bg-warning/10 px-3 py-2 text-caption text-foreground">
          This server was restored from a backup. {paused} of your access tokens {paused === 1 ? "is" : "are"} paused.{" "}
          <a href={siteLinks.pausedTokens} className="text-accent link-underline">Confirm in Settings</a>
        </p>
      )}
    </>
  );
}
