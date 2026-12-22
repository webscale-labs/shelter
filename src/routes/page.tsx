import { visitorUser } from "$/auth";
import { projectInvites } from "$/collaborators";
import { overview } from "$/overview";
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
                <ThemeSwitcher size="icon-sm" />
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
