import { overview } from "$/overview";
import { allProjects } from "$/projects";
import { ProjectList } from "@/components/project-list";
import { Badge } from "@/components/ui/badge";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Separator } from "@/components/ui/separator";
import { ThemeSwitcher } from "@/components/ui/theme-switcher";

export default async function Home() {
  const [{ version, store }, projects] = await Promise.all([overview(), allProjects()]);

  return (
    <div className="min-h-dvh bg-background text-foreground">
      <header className="border-b border-border bg-card">
        <div className="mx-auto flex h-14 max-w-4xl items-center justify-between gap-4 px-6">
          <div className="flex items-baseline gap-2.5">
            <span className="font-display text-tab text-foreground">shelter</span>
            <span className="text-caption text-muted-foreground">give your code a good home</span>
          </div>
          <div className="flex items-center gap-2">
            <Badge tone="neutral" size="sm">
              <span className="font-mono">v{version}</span>
            </Badge>
            <ThemeSwitcher />
          </div>
        </div>
      </header>

      <main className="mx-auto flex max-w-4xl flex-col gap-6 px-6 py-8">
        <Card>
          <CardHeader>
            <CardTitle>Server overview</CardTitle>
            <CardDescription>
              A Jujutsu-native project host. Inspect the protocol info at{" "}
              <a
                href="/api/v1/info"
                className="font-mono text-accent underline decoration-accent/40 underline-offset-4 hover:decoration-accent"
              >
                /api/v1/info
              </a>
              .
            </CardDescription>
          </CardHeader>
          <CardContent className="flex flex-wrap items-center gap-2 text-caption text-muted-foreground">
            <span>Store:</span>
            <code className="rounded-sm border border-border bg-secondary px-1.5 py-0.5 font-mono text-foreground">
              {store}
            </code>
          </CardContent>
        </Card>

        <section className="flex flex-col gap-3">
          <div className="flex items-center justify-between gap-2">
            <h2 className="font-display text-tab text-foreground">Projects</h2>
          </div>
          <Separator />
          <ProjectList projects={projects} />
        </section>
      </main>
    </div>
  );
}
