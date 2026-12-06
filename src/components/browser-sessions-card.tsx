"use client";

import { FormErrors, useField, useForm } from "@treatjs/react";
import { signOutBrowserSession, type BrowserSessionSummary } from "$/browser_sessions";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { forgetShapes } from "@/components/ui/skeleton";

const timestamp = new Intl.DateTimeFormat("en", { dateStyle: "medium", timeStyle: "short", timeZone: "UTC" });

export function BrowserSessionsCard({ sessions }: { readonly sessions: BrowserSessionSummary[] }) {
  return (
    <Card className="gap-3.5 p-3.5 md:p-[18px]">
      <div className="grid gap-[3px]">
        <h2 className="text-body font-bold">Browser sessions</h2>
        <p className="text-caption text-muted-foreground">Browsers signed in to your Shelter account.</p>
      </div>
      {sessions.length === 0 ? (
        <p className="rounded-md border border-dashed px-3 py-6 text-center text-caption text-muted-foreground">No active browser sessions.</p>
      ) : (
        <ul aria-label="Browser sessions" className="divide-y rounded-md border">
          {sessions.map((session) => <BrowserSessionRow key={session.key} session={session} />)}
        </ul>
      )}
    </Card>
  );
}

function BrowserSessionRow({ session }: { readonly session: BrowserSessionSummary }) {
  const form = useForm(signOutBrowserSession, { key: session.key, initial: { sessionKey: session.key } });
  const sessionKey = useField(form.fields.sessionKey);
  const name = browserName(session.userAgent);
  const keyPrefix = session.key.slice(0, 12);
  return (
    <li className="px-3 py-3 md:px-3.5">
      <form
        {...form.props}
        className="flex flex-col gap-2"
        onSubmit={(event) => {
          if (session.current) forgetShapes();
          form.props.onSubmit?.(event);
        }}
      >
        {form.hidden}
        <input {...sessionKey.input({ type: "hidden" })} />
        <div className="flex items-center gap-3">
          <div className="flex min-w-0 flex-1 flex-col gap-1 lg:flex-row lg:items-center lg:justify-between lg:gap-3">
            <div className="flex min-w-0 flex-wrap items-center gap-1.5 text-label">
              <span className="font-semibold" title={session.userAgent ?? undefined}>{name}</span>
              <span className="font-mono text-caption text-muted-foreground">{keyPrefix}</span>
              {session.current && <Badge size="sm" tone="accent">This browser</Badge>}
            </div>
            <div className="text-caption text-muted-foreground">
              Signed in <SessionTime seconds={session.signedIn} /> · Last seen <SessionTime seconds={session.lastSeen} /> UTC
            </div>
          </div>
          <Button
            type="submit"
            variant="secondary"
            size="sm"
            className="md:h-8 md:text-label"
            disabled={form.pending}
            aria-label={session.current ? "Sign out this browser" : `Sign out ${name} session ${keyPrefix}`}
          >
            Sign out
          </Button>
        </div>
        <FormErrors form={form} />
      </form>
    </li>
  );
}

function SessionTime({ seconds }: { seconds: number }) {
  const date = new Date(seconds * 1000);
  return <time dateTime={date.toISOString()}>{timestamp.format(date)}</time>;
}

function browserName(agent: string | null): string {
  if (!agent) return "Unknown browser";
  // Check derivative browser tokens before Chrome and Safari, which many agents also include.
  const family = /\bEdg(?:A|iOS)?\//.test(agent) ? "Edge"
    : /\bOPR\//.test(agent) ? "Opera"
      : /\bSamsungBrowser\//.test(agent) ? "Samsung Internet"
        : /\b(?:Firefox|FxiOS)\//.test(agent) ? "Firefox"
          : /\b(?:HeadlessChrome|Chrome|CriOS|Chromium)\//.test(agent) ? "Chrome"
            : /\bSafari\//.test(agent) ? "Safari"
              : "Unknown browser";
  const platform = /\b(?:iPhone|iPad|iPod)\b/.test(agent) ? "iOS"
    : /\bAndroid\b/.test(agent) ? "Android"
      : /\bWindows\b/.test(agent) ? "Windows"
        : /\bCrOS\b/.test(agent) ? "ChromeOS"
          : /\bMacintosh\b/.test(agent) ? "macOS"
            : /\bLinux\b/.test(agent) ? "Linux"
              : null;
  return platform ? `${family} on ${platform}` : family;
}
