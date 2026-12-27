import { githubAuthEnabled, visitorUser } from "$/auth";
import { GitHubSignInForm } from "@/components/github-sign-in-form";
import { KeptDraftNote } from "@/components/wiki/drafts";
import { siteLinks } from "@/components/shell/links";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { Snippet } from "@/components/ui/snippet";
import { localPath } from "@/lib/project-route";
import type { PageProps } from "./$types";

/** `SignInProblem` in `auth.rs`. */
const PROBLEMS: Record<string, string> = {
  refused: "This GitHub account can’t sign in here.",
  too_many_attempts: "Too many attempts. Try again in a minute.",
  failed: "Signing in with GitHub didn’t work. Try again.",
};

export default async function SignInPage({ request, response }: PageProps) {
  // Browsers drop tabs and line breaks from a URL, so `/\t/host` would lead off the site.
  const next = localPath(request.searchParams.get("next")?.replace(/[\t\r\n]/g, "") ?? "") ?? siteLinks.home;
  const problem = PROBLEMS[request.searchParams.get("problem") ?? ""];
  const [user, enabled] = await Promise.all([visitorUser(), githubAuthEnabled()]);
  if (user) {
    return response.redirectLocal(next);
  }

  return (
    <div className="flex min-h-dvh flex-col items-center justify-center bg-background px-8 py-18 text-foreground">
      <div className="flex w-full max-w-[400px] flex-col items-center gap-7">
        <div className="flex flex-col items-center gap-1 text-center">
          <h1 className="font-display text-4xl font-semibold tracking-tight text-foreground">
            shelter
          </h1>
          <p className="text-caption text-muted-foreground">give your code a good home</p>
        </div>

        <Card className="w-full gap-3.5 rounded-lg p-6">
          <CardHeader className="p-0">
            <CardTitle className="text-lg">Sign in to Shelter</CardTitle>
          </CardHeader>
          <CardContent className="flex flex-col gap-3.5 p-0">
            {!enabled && (
              <p className="rounded-sm border border-border bg-secondary px-3 py-2 text-caption text-muted-foreground">
                GitHub OAuth is not configured on this server yet. Set{" "}
                <code className="font-mono text-foreground">GITHUB_CLIENT_ID</code> and{" "}
                <code className="font-mono text-foreground">GITHUB_CLIENT_SECRET</code>.
              </p>
            )}

            {problem !== undefined && <p role="alert" className="text-caption text-destructive">{problem}</p>}
            <KeptDraftNote />
            <GitHubSignInForm next={next} disabled={!enabled} />

            <div className="flex flex-col gap-1.5 rounded-md border border-border bg-card-muted px-3 py-2.5">
              <p className="text-caption font-semibold text-foreground">Signing in the CLI?</p>
              <Snippet prompt className="w-full">
                shl auth login
              </Snippet>
            </div>
          </CardContent>
        </Card>

        <p className="text-center text-caption text-muted-foreground">
          Invite-only instance · Ask an admin to invite your GitHub account.
        </p>
      </div>
    </div>
  );
}
