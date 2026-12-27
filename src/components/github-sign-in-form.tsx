"use client";

import { FormErrors, useForm } from "@treatjs/react";
import { startGithubSignIn } from "$/auth";
import { HiddenFields } from "@/components/hidden-fields";
import { Button } from "@/components/ui/button";

export function GitHubSignInForm({
  next = "/",
  disabled = false,
}: {
  readonly next?: string;
  readonly disabled?: boolean;
}) {
  const form = useForm(startGithubSignIn, { key: next, initial: { next } });

  return (
    <form {...form.props} className="flex flex-col gap-3">
      {form.hidden}
      <HiddenFields fields={[form.fields.next]} />
      <FormErrors form={form} />
      <Button type="submit" variant="primary" size="lg" disabled={disabled} className="w-full">
        Sign in with GitHub
      </Button>
    </form>
  );
}
