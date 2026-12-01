"use client";

import { FormErrors, useField, useForm } from "@treatjs/vite/forms";
import { startGithubSignIn } from "$/auth";
import { Button } from "@/components/ui/button";

export function GitHubSignInForm({
  next = "/",
  disabled = false,
}: {
  readonly next?: string;
  readonly disabled?: boolean;
}) {
  const form = useForm(startGithubSignIn, { initial: { next } });
  const nextField = useField(form.fields.next);

  return (
    <form {...form.props} className="flex flex-col gap-3">
      {form.hidden}
      <input {...nextField.input({ type: "hidden" })} />
      <FormErrors form={form} />
      <Button type="submit" variant="primary" size="lg" disabled={disabled} className="w-full">
        Sign in with GitHub
      </Button>
    </form>
  );
}
