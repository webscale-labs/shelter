import { currentUser } from "$/auth";
import { browserSessions } from "$/browser_sessions";
import { deviceSessionFresh } from "$/device";
import { signingKeys } from "$/signing_keys";
import { apiTokens, cliSessions } from "$/tokens";
import { ApiTokensCard, CliSessionsCard, SigningKeysCard } from "@/components/account-keys";
import { BrowserSessionsCard } from "@/components/browser-sessions-card";
import { ProfileSettingsForm } from "@/components/profile-settings-form";
import { siteLinks } from "@/components/shell/links";
import { Card } from "@/components/ui/card";
import { Snippet } from "@/components/ui/snippet";
import { cn } from "@/lib/utils";

const sections = [
  ["", "Account", siteLinks.settings],
  ["keys", "Keys & access tokens", siteLinks.keys],
  ["sessions", "Sessions", siteLinks.sessions],
] as const;

export type AccountSettingsSection = (typeof sections)[number][0];

/**
 * The signed-in user's profile, keys and manually issued tokens, or browser and CLI sessions.
 */
export async function AccountSettings({ section }: { section: AccountSettingsSection }) {
  let content: React.ReactNode;
  if (section === "keys") {
    const [tokens, keys, fresh] = await Promise.all([apiTokens(), signingKeys(), deviceSessionFresh()]);
    content = (
      <div className="flex min-w-0 flex-col gap-4">
        <ApiTokensCard tokens={tokens} />
        <SigningKeysCard signingKeys={keys} fresh={fresh} />
      </div>
    );
  } else if (section === "sessions") {
    const [browsers, cli] = await Promise.all([browserSessions(), cliSessions()]);
    content = (
      <div className="flex min-w-0 flex-col gap-4">
        <BrowserSessionsCard sessions={browsers} />
        <CliSessionsCard sessions={cli} />
      </div>
    );
  } else {
    const user = await currentUser();
    content = (
      <div className="flex min-w-0 flex-col gap-4">
        <ProfileSettingsForm user={user} />
        <Card className="gap-3.5 p-4 lg:p-[18px]">
          <div>
            <h2 className="font-semibold">Command line</h2>
            <p className="text-caption text-muted-foreground">
              Sign in <code className="font-mono">shl</code> from your terminal: it opens this site to approve the
              device and stores an API token. Every request to Shelter needs one.
            </p>
          </div>
          <Snippet prompt className="w-full">
            shl auth login
          </Snippet>
          <p className="text-caption text-muted-foreground">
            Manage CLI sign-ins in <a href={siteLinks.sessions} className="text-accent link-underline">Sessions</a>.
            Manage API tokens and commit signing keys in{" "}
            <a href={siteLinks.keys} className="text-accent link-underline">Keys &amp; access tokens</a>
            .
          </p>
        </Card>
      </div>
    );
  }
  return (
    <section aria-labelledby="account-settings-title" className="flex min-w-0 flex-col gap-4 md:gap-5">
      <header className="flex items-center justify-between gap-2">
        <h1 id="account-settings-title" className="font-display text-tab">
          Settings
        </h1>
      </header>
      <div className="grid min-w-0 items-start gap-4 md:grid-cols-[11rem_minmax(0,1fr)] lg:grid-cols-[15rem_minmax(0,1fr)] lg:gap-6">
        <nav
          aria-label="Settings sections"
          className="flex min-w-0 gap-0.5 overflow-x-auto rounded-md border bg-secondary p-0.5 md:flex-col md:bg-card md:p-2"
        >
          {sections.map(([id, label, href]) => (
            <a
              key={id}
              href={href}
              aria-current={section === id ? "page" : undefined}
              className={cn(
                "whitespace-nowrap rounded-sm px-2 py-1 text-caption focus-ring md:px-2.5 md:py-2 md:text-label",
                section === id
                  ? "bg-background text-foreground md:bg-secondary md:font-semibold"
                  : "text-muted-foreground hover:bg-background/60 md:text-foreground md:hover:bg-secondary/60",
              )}
            >
              {label}
            </a>
          ))}
        </nav>
        <div className="min-w-0">{content}</div>
      </div>
    </section>
  );
}
