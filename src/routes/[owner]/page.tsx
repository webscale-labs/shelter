import { userProfile } from "$/profiles";
import { UserProfile } from "@/components/user-profile";
import { SearchArea } from "@/components/shell/command-palette";

import type { PageProps } from "./$types";

export default async function ProfilePage({ request, response }: PageProps) {
  const { owner } = request.params;
  if (!owner.startsWith("@") || owner.length === 1) return response.notFound();
  const tab = request.searchParams.get("tab");
  const section = tab === "proposals" || tab === "activity" ? tab : "projects";
  const profile = await userProfile(owner.slice(1), section);
  if (profile === null) return response.notFound();

  return (
    <>
      <SearchArea />
      <UserProfile profile={profile} section={section} />
    </>
  );
}
