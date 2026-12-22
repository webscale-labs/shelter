"use client";

import { FormErrors, useForm } from "@treatjs/react";
import { signOutBrowserSession, type BrowserSessionSummary } from "$/browser_sessions";
import { HiddenFields } from "@/components/hidden-fields";
import { EmptyNote } from "@/components/empty-state";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { useSignOut } from "@/components/sign-out";
import { SettingsSection } from "@/components/settings-nav";

export function BrowserSessionsSection({ sessions }: { readonly sessions: BrowserSessionSummary[] }) {
  return (
    <SettingsSection id="browser-sessions" title="Browser sessions"
      description={<p className="text-caption text-muted-foreground">Browsers signed in to your Shelter account.</p>}>
      {sessions.length === 0 ? (
        <EmptyNote>No active browser sessions.</EmptyNote>
      ) : (
        <ul aria-label="Browser sessions" className="divide-y rounded-md border">
          {sessions.map((session) => <BrowserSessionRow key={session.key} session={session} />)}
        </ul>
      )}
    </SettingsSection>
  );
}

function BrowserSessionRow({ session }: { readonly session: BrowserSessionSummary }) {
  const form = useForm(signOutBrowserSession, { key: session.key, initial: { sessionKey: session.key } });
  const { signOut, question } = useSignOut(() => form.submit());
  const name = browserName(session.userAgent);
  const keyPrefix = session.key.slice(0, 12);
  return (
    <li className="px-3 py-3 md:px-3.5">
      <form
        {...form.props}
        className="flex flex-col gap-2"
        onSubmit={(event) => {
          if (session.current) {
            event.preventDefault();
            signOut();
          } else {
            form.props.onSubmit?.(event);
          }
        }}
      >
        {form.hidden}
        <HiddenFields fields={[form.fields.sessionKey]} />
        <div className="flex items-center gap-3">
          <div className="flex min-w-0 flex-1 flex-col gap-1 lg:flex-row lg:items-center lg:justify-between lg:gap-3">
            <div className="flex min-w-0 flex-wrap items-center gap-1.5 text-label">
              <span className="font-semibold" title={session.userAgent ?? undefined}>{name}</span>
              <span className="font-mono text-caption text-muted-foreground">{keyPrefix}</span>
              {session.current && <Badge size="sm" tone="accent">This browser</Badge>}
            </div>
            <div className="text-caption text-muted-foreground">
              Signed in <Time value={session.signedIn} format="dateTime" /> · Last seen <Time value={session.lastSeen} format="dateTime" />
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
      {question}
    </li>
  );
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
