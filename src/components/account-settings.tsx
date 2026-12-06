import { currentUser } from "$/auth";
import { deviceSessionFresh } from "$/device";
import { signingKeys } from "$/signing_keys";
import { apiTokens } from "$/tokens";
import { ApiTokensCard, SigningKeysCard } from "@/components/account-keys";
import { Avatar, AvatarFallback, AvatarImage } from "@/components/ui/avatar";
import { Card } from "@/components/ui/card";
import { Snippet } from "@/components/ui/snippet";
import { cn } from "@/lib/utils";

const sections = [
  ["", "Account"],
  ["keys", "Keys & access tokens"],
] as const;

export type AccountSettingsSection = (typeof sections)[number][0];

/**
 * The signed-in user's settings: the page `section` (`""` for Account, the GitHub profile and how
 * to sign in the CLI; `keys` for API tokens and SSH signing keys).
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
  } else {
    const user = await currentUser();
    content = (
      <div className="flex min-w-0 flex-col gap-4">
        <Card className="gap-3.5 p-4 lg:p-[18px]">
          <div>
            <h2 className="font-semibold">Profile</h2>
            <p className="text-caption text-muted-foreground">
              Shelter copies your name, avatar, bio, and email from GitHub each time you sign in.
            </p>
          </div>
          <div className="flex items-center gap-3">
            <Avatar size="lg">
              {user.avatarUrl != null && <AvatarImage src={user.avatarUrl} alt="" />}
              <AvatarFallback>{user.displayName.slice(0, 1) || user.username.slice(0, 1)}</AvatarFallback>
            </Avatar>
            <div className="flex min-w-0 flex-col">
              <span className="truncate font-semibold">{user.displayName || user.username}</span>
              <span className="truncate text-caption text-muted-foreground">@{user.username}</span>
            </div>
          </div>
          <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-1.5 text-label">
            <dt className="text-muted-foreground">Email</dt>
            <dd className="truncate">{user.email}</dd>
            <dt className="text-muted-foreground">Role</dt>
            <dd>{user.isAdmin ? "Server admin" : "Member"}</dd>
          </dl>
        </Card>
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
            Manage its tokens and your commit signing keys in{" "}
            <a href="/settings/keys" className="text-accent link-underline">
              Keys &amp; access tokens
            </a>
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
          {sections.map(([id, label]) => (
            <a
              key={id}
              href={id ? `/settings/${id}` : "/settings"}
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
