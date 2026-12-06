import { AccountSettings } from "@/components/account-settings";

/** The signed-in user's API tokens and SSH signing keys. */
export default function KeysSettingsPage() {
  return AccountSettings({ section: "keys" });
}
