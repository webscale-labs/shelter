import { deviceSessionFresh, pendingDevice } from "$/device";
import { href } from "$routes";
import { DeviceDecisionForms } from "@/components/device-approval";
import { GitHubSignInForm } from "@/components/github-sign-in-form";
import { siteLinks } from "@/components/shell/links";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Snippet } from "@/components/ui/snippet";
import { plural } from "@/lib/format";
import { withSearch } from "@/lib/project-route";
import type { PageProps } from "./$types";

/** What each scope of a device client lets it do. */
const SCOPE_TEXT: Partial<Record<string, string>> = {
  api: "Act as you: clone, fetch, and push projects, open and update proposals, and manage your signing keys.",
};

/**
 * The device verification page of `shl auth login` (RFC 8628). Its route middleware sends a
 * signed-out visitor to `/sign-in` and counts the entry of a user code before this render. Without
 * a code it asks for one; with a pending one it shows the request with Approve and Deny. Nothing
 * here decides: only those explicit actions do, and they come back with `decision`.
 */
export default async function DevicePage({ request }: PageProps) {
  const userCode = request.searchParams.get("user_code")?.trim() || null;
  const decision = request.searchParams.get("decision");

  let content: React.ReactNode;
  if (decision === "approved" || decision === "denied") {
    content = <DecisionCard approved={decision === "approved"} />;
  } else if (!(await deviceSessionFresh())) {
    const next = withSearch(href("/device"), userCode ? new URLSearchParams({ user_code: userCode }) : undefined);
    content = (
      <Card className="w-full gap-3.5 rounded-lg p-6">
        <CardHeader className="p-0">
          <CardTitle className="text-lg">Confirm it’s you</CardTitle>
          <CardDescription>
            Connecting a device needs a recent sign-in. Sign in again, and you’ll come back here.
          </CardDescription>
        </CardHeader>
        <CardContent className="p-0">
          <GitHubSignInForm next={next} />
        </CardContent>
      </Card>
    );
  } else {
    const pending = userCode === null ? null : await pendingDevice(userCode);
    content = pending ? (
      <Card className="w-full gap-4 rounded-lg p-6">
        <CardHeader className="p-0">
          <CardTitle className="text-lg">{pending.clientName} wants to access your account</CardTitle>
          <CardDescription>
            Approve only if you just ran <code className="font-mono text-foreground">shl auth login</code> and
            your terminal shows this code. Never approve a code someone sent you.
          </CardDescription>
        </CardHeader>
        <CardContent className="flex flex-col gap-4 p-0">
          <div className="flex flex-col items-center gap-1 rounded-md border border-border bg-card-muted px-3 py-3">
            <span className="text-caption text-muted-foreground">Code</span>
            <span id="device-code" className="font-mono text-2xl font-semibold tracking-widest text-foreground">
              {pending.userCode}
            </span>
          </div>
          <div className="flex flex-col gap-1.5">
            <span className="text-caption font-semibold text-foreground">Access</span>
            <ul className="flex flex-col gap-1.5">
              {pending.scopes.map((scope) => (
                <li key={scope} className="flex items-start gap-2 text-caption text-muted-foreground">
                  <Badge size="sm" tone="outline" className="font-mono">
                    {scope}
                  </Badge>
                  <span>{SCOPE_TEXT[scope] ?? "Access to your account."}</span>
                </li>
              ))}
            </ul>
          </div>
          <p className="text-caption text-muted-foreground">
            The request expires{" "}
            <time dateTime={pending.expiresAt}>{relativeExpiry(pending.expiresAt)}</time>. An approval
            creates an API token named “{pending.clientName}” for 90 days; revoke it any time in{" "}
            <a href={siteLinks.keys} className="text-accent link-underline">
              Keys &amp; access tokens
            </a>
            .
          </p>
          <DeviceDecisionForms userCode={pending.userCode} />
        </CardContent>
      </Card>
    ) : (
      <Card className="w-full gap-3.5 rounded-lg p-6">
        <CardHeader className="p-0">
          <CardTitle className="text-lg">Connect a device</CardTitle>
          <CardDescription>Enter the code that your terminal shows.</CardDescription>
        </CardHeader>
        <CardContent className="flex flex-col gap-3.5 p-0">
          {userCode !== null && (
            <p role="alert" className="text-caption text-destructive">
              This code is wrong, used, or expired. Run <code className="font-mono">shl auth login</code> again for a
              new one.
            </p>
          )}
          <form method="get" action={href("/device")} className="flex flex-col gap-2.5">
            <label htmlFor="device-user-code" className="text-caption font-semibold text-foreground">
              Code
            </label>
            <Input
              id="device-user-code"
              name="user_code"
              placeholder="XXXX-XXXX"
              autoComplete="off"
              autoCapitalize="characters"
              spellCheck={false}
              required
              className="font-mono uppercase tracking-widest"
            />
            <Button type="submit" variant="primary" size="lg" className="w-full">
              Continue
            </Button>
          </form>
          <div className="flex flex-col gap-1.5 rounded-md border border-border bg-card-muted px-3 py-2.5">
            <p className="text-caption font-semibold text-foreground">No code yet?</p>
            <Snippet prompt className="w-full">
              shl auth login
            </Snippet>
          </div>
        </CardContent>
      </Card>
    );
  }

  return <div className="mx-auto flex w-full max-w-[440px] flex-col gap-4 py-6">{content}</div>;
}

function DecisionCard({ approved }: { readonly approved: boolean }) {
  return (
    <Card className="w-full gap-3 rounded-lg p-6">
      <CardHeader className="p-0">
        <CardTitle className="text-lg">{approved ? "Device connected" : "Request denied"}</CardTitle>
        <CardDescription>
          {approved
            ? "Return to your terminal: shl finishes signing in on its own."
            : "The device got no access. Return to your terminal; shl stops waiting."}
        </CardDescription>
      </CardHeader>
      {approved && (
        <CardContent className="p-0 text-caption text-muted-foreground">
          You can see and revoke its token in{" "}
          <a href={siteLinks.keys} className="text-accent link-underline">
            Keys &amp; access tokens
          </a>
          .
        </CardContent>
      )}
    </Card>
  );
}

/** "in N minutes" until `expiresAt`, read at render time. */
function relativeExpiry(expiresAt: string): string {
  const minutes = Math.max(0, Math.round((new Date(expiresAt).getTime() - Date.now()) / 60_000));
  if (minutes === 0) return "in less than a minute";
  return `in ${minutes} ${plural(minutes, "minute")}`;
}
