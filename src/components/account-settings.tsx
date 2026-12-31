import { currentUser } from "$/auth";
import { backupStatus } from "$/backup_status";
import { browserSessions } from "$/browser_sessions";
import { deviceSessionFresh } from "$/device";
import { signingKeys } from "$/signing_keys";
import { apiTokens, cliSessions, pausedTokens } from "$/tokens";
import { ApiTokensSection, CliSessionsSection, SigningKeysSection } from "@/components/account-keys";
import { BackupsSection } from "@/components/backups-section";
import { BrowserSessionsSection } from "@/components/browser-sessions";
import { CiRunnersSection } from "@/components/ci/runners-settings";
import { PausedTokensSection } from "@/components/paused-tokens";
import { ProfileSettingsForm } from "@/components/profile-settings-form";
import { SettingsNav, SettingsSection } from "@/components/settings-nav";
import { siteLinks } from "@/components/shell/links";
import { Card } from "@/components/ui/card";
import { Snippet } from "@/components/ui/snippet";

/** The sidebar links, each to the first section of its group. */
const sections = [
  ["profile", "Account"],
  ["api-tokens", "Keys & access tokens"],
  ["browser-sessions", "Sessions"],
] as const;

/** Those that only server admins have. */
const adminSections = [["ci-runners", "CI runners"], ["backups", "Backups"]] as const;

/**
 * The signed-in user's settings in one panel: profile and CLI sign-in, keys and manually issued
 * tokens, then browser and CLI sessions.
 */
export async function AccountSettings() {
  const [user, tokens, paused, keys, fresh, browsers, cli] = await Promise.all([
    currentUser(), apiTokens(), pausedTokens(), signingKeys(), deviceSessionFresh(), browserSessions(), cliSessions(),
  ]);
  const backups = user.isAdmin ? await backupStatus() : null;
  const navSections = user.isAdmin ? [...sections, ...adminSections] : sections;
  return (
    <section aria-labelledby="account-settings-title" className="flex min-w-0 flex-col gap-4 md:gap-5">
      <header>
        <h1 id="account-settings-title" className="font-display text-tab">Settings</h1>
      </header>
      <div className="grid min-w-0 items-start gap-4 md:grid-cols-[11rem_minmax(0,1fr)] lg:grid-cols-[15rem_minmax(0,1fr)] lg:gap-6">
        <SettingsNav label="Settings sections" base={siteLinks.settings} sections={navSections} />
        <div className="flex min-w-0 flex-col gap-4">
          <Card className="min-w-0 gap-0 p-0">
            <ProfileSettingsForm user={user} />
          </Card>
          <Card className="min-w-0 gap-0 p-0">
            <SettingsSection id="command-line" title="Command line" description={<>
              Sign in <code className="font-mono">shl</code> from your terminal: it opens this site to approve the
              device and stores an API token. Every request to Shelter needs one.
            </>}>
              <Snippet prompt className="w-full">
                shl auth login
              </Snippet>
              <p className="text-caption text-muted-foreground">
                Manage CLI sign-ins in <a href={`${siteLinks.settings}#cli-sessions`} className="text-accent link-underline">CLI sessions</a>.
                Manage API tokens and commit signing keys in{" "}
                <a href={siteLinks.keys} className="text-accent link-underline">Keys &amp; access tokens</a>
                .
              </p>
            </SettingsSection>
          </Card>
          {paused.length > 0 && (
            <Card className="min-w-0 gap-0 p-0">
              <PausedTokensSection tokens={paused} />
            </Card>
          )}
          <Card className="min-w-0 gap-0 p-0">
            <ApiTokensSection tokens={tokens} />
          </Card>
          <Card className="min-w-0 gap-0 p-0">
            <SigningKeysSection signingKeys={keys} fresh={fresh} />
          </Card>
          <Card className="min-w-0 gap-0 p-0">
            <BrowserSessionsSection sessions={browsers} />
          </Card>
          <Card className="min-w-0 gap-0 p-0">
            <CliSessionsSection sessions={cli} />
          </Card>
          {user.isAdmin && (
            <Card className="min-w-0 gap-0 p-0">
              <CiRunnersSection path={null} />
            </Card>
          )}
          {backups && (
            <Card className="min-w-0 gap-0 p-0">
              <BackupsSection status={backups} />
            </Card>
          )}
        </div>
      </div>
    </section>
  );
}
