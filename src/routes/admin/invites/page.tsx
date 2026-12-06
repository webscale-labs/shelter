import { contributorAdmin } from "$/auth";
import { AdminInvites } from "@/components/admin-invites";

export default async function AdminInvitesPage() {
  const { pendingInvites, people } = await contributorAdmin();

  return (
    <>
      <h1 className="font-display text-lead font-normal">Contributors</h1>
      <AdminInvites pendingInvites={pendingInvites} people={people} />
    </>
  );
}
