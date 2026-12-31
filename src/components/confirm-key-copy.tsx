"use client";

import { FormErrors, useForm } from "@treatjs/react";
import { confirmKeyCopy } from "$/backup_status";
import { ActionForm } from "@/components/action-form";
import { Button } from "@/components/ui/button";

/** Asks an admin for a copy of `secrets.key`, whose SHA-256 begins with `fingerprint`. */
export function ConfirmKeyCopy({ fingerprint }: { readonly fingerprint: string }) {
  const form = useForm(confirmKeyCopy, { key: fingerprint, initial: { key: fingerprint } });
  return (
    <ActionForm form={form} fields={[form.fields.key]}
      className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2.5 rounded-md border border-warning/40 bg-warning/10 px-3 py-2.5">
      <div className="min-w-0 flex-1 basis-64 text-caption">
        <p className="font-semibold">Is there a copy of secrets.key in another place?</p>
        <p>
          Without it, nobody can read a backup. <code className="font-mono">sha256sum secrets.key</code> begins with{" "}
          <code className="wrap-anywhere font-mono">{fingerprint}</code>.
        </p>
        <FormErrors form={form} />
      </div>
      <Button type="submit" variant="secondary" size="sm" disabled={form.pending}>I have a copy</Button>
    </ActionForm>
  );
}
