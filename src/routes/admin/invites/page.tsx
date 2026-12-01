import { href } from "$routes";
import { currentUser, listInvites } from "$/auth";
import { AdminInvites } from "@/components/admin-invites";
import { SignOutButton } from "@/components/sign-out-button";
import { Badge } from "@/components/ui/badge";
import { ThemeSwitcher } from "@/components/ui/theme-switcher";

export default async function AdminInvitesPage() {
  const [user, invites] = await Promise.all([currentUser(), listInvites()]);
  const pendingCount = invites.filter((invite) => !invite.acceptedAt).length;
  const acceptedCount = invites.length - pendingCount;

  return (
    <div className="min-h-dvh bg-background text-foreground">
      {/* TODO(shared-ui-shell): Replace this placeholder header with the shared app shell/header once added. */}
      <header className="border-b border-border bg-card">
        <div className="mx-auto flex h-14 max-w-6xl items-center justify-between gap-4 px-8">
          <div className="flex items-baseline gap-2.5">
            <a href={href("/")} className="font-display text-tab text-foreground hover:underline">
              shelter
            </a>
            <span className="text-caption text-muted-foreground">admin</span>
          </div>
          <div className="flex items-center gap-2">
            <Badge tone="neutral" size="sm">
              <span className="font-mono">@{user.username}</span>
            </Badge>
            <SignOutButton />
            <ThemeSwitcher />
          </div>
        </div>
      </header>

      <main className="mx-auto flex max-w-6xl flex-col gap-5 px-8 py-7">
        <div className="flex flex-col gap-1">
          <h1 className="font-display text-2xl font-semibold text-foreground">Shelter admin</h1>
          <p className="text-caption text-muted-foreground">
            Invite-only GitHub access · {pendingCount} pending · {acceptedCount} accepted
          </p>
        </div>

        <AdminInvites initialInvites={invites} />
      </main>
    </div>
  );
}
