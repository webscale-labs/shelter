import { href } from "$routes";
import { currentUser } from "$/auth";
import { overview } from "$/overview";
import { allProjects } from "$/projects";
import { ProjectList } from "@/components/project-list";
import { SignOutButton } from "@/components/sign-out-button";
import { Badge } from "@/components/ui/badge";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { Snippet } from "@/components/ui/snippet";
import { ThemeSwitcher } from "@/components/ui/theme-switcher";

export default async function Home() {
  const [user, { version, store }, projects] = await Promise.all([
    currentUser(),
    overview(),
    allProjects(),
  ]);

  return (
    <div className="min-h-dvh bg-background text-foreground">
      {/* TODO(shared-ui-shell): Replace this placeholder header with the shared app shell/header once added. */}
      <header className="border-b border-border bg-card">
        <div className="mx-auto flex h-14 max-w-6xl items-center justify-between gap-4 px-8">
          <div className="flex items-baseline gap-2.5">
            <span className="font-display text-tab text-foreground">shelter</span>
            <span className="text-caption text-muted-foreground">give your code a good home</span>
          </div>
          <div className="flex items-center gap-2">
            {user.isAdmin && (
              <a
                href={href("/admin/invites")}
                className="text-caption text-accent underline decoration-accent/40 underline-offset-4 hover:decoration-accent"
              >
                Admin invites
              </a>
            )}
            <Badge tone="neutral" size="sm">
              <span className="font-mono">@{user.username}</span>
            </Badge>
            <SignOutButton />
            <ThemeSwitcher />
          </div>
        </div>
      </header>

      <main className="mx-auto flex max-w-6xl flex-col gap-5 px-8 py-7">
        <div className="flex flex-col items-start gap-4 lg:flex-row">
          <section className="flex w-full min-w-0 flex-1 flex-col gap-3">
            <ProjectList projects={projects} />
          </section>

          <aside className="flex w-full shrink-0 flex-col gap-3 lg:w-[300px]">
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
                <CardTitle>Server</CardTitle>
              </CardHeader>
              <CardContent className="flex flex-col gap-1.5 p-0 text-caption">
                <div className="flex items-center justify-between gap-2">
                  <span className="text-muted-foreground">Version</span>
                  <span className="font-mono font-semibold text-foreground">v{version}</span>
                </div>
                <div className="flex items-center justify-between gap-2">
                  <span className="text-muted-foreground">Projects</span>
                  <span className="font-mono font-semibold text-foreground">{projects.length}</span>
                </div>
                <div className="flex items-center justify-between gap-2">
                  <span className="text-muted-foreground">Protocol</span>
                  <a
                    href="/api/v1/info"
                    className="font-mono text-accent underline decoration-accent/40 underline-offset-4 hover:decoration-accent"
                  >
                    /api/v1/info
                  </a>
                </div>
                <p className="truncate pt-1 font-mono text-[11px] text-muted-foreground" title={store}>
                  {store}
                </p>
              </CardContent>
            </Card>
          </aside>
        </div>
      </main>
    </div>
  );
}
