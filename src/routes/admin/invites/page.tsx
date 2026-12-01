import { listInvites } from "$/auth";
import { AdminInvites } from "@/components/admin-invites";

export default async function AdminInvitesPage() {
  const invites = await listInvites();
  const pendingCount = invites.filter((invite) => !invite.acceptedAt).length;
  const acceptedCount = invites.length - pendingCount;

  return (
    <>
      <div className="flex flex-col gap-1">
        <h1 className="font-display text-2xl font-semibold text-foreground">Shelter admin</h1>
        <p className="text-caption text-muted-foreground">
          Invite-only GitHub access · {pendingCount} pending · {acceptedCount} accepted
        </p>
      </div>

      <AdminInvites initialInvites={invites} />
    </>
  );
}
