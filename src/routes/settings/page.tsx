import { AccountSettings } from "@/components/account-settings";

/** The signed-in user's account: the GitHub profile and how to sign in the CLI. */
export default function SettingsPage() {
  return AccountSettings({ section: "" });
}
