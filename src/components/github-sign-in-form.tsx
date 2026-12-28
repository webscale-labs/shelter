"use client";

import { FormErrors, useForm } from "@treatjs/react";
import { startGithubSignIn } from "$/auth";
import { ActionForm } from "@/components/action-form";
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
    <ActionForm form={form} fields={[form.fields.next]} className="flex flex-col gap-3">
      <FormErrors form={form} />
      <Button type="submit" variant="primary" size="lg" disabled={disabled} className="w-full">
        Sign in with GitHub
      </Button>
    </ActionForm>
  );
}
