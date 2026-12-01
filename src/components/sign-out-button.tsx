"use client";

import { useForm } from "@treatjs/vite/forms";
import { signOut } from "$/auth";
import { Button } from "@/components/ui/button";

export function SignOutButton() {
  const form = useForm(signOut);

  return (
    <form {...form.props}>
      {form.hidden}
      <Button type="submit" variant="ghost" size="sm">
        Sign out
      </Button>
    </form>
  );
}
