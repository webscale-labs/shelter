"use client";

import { FormErrors, useForm } from "@treatjs/react";
import type { HeldRestore } from "$/backup_status";
import { confirmRestore } from "$/backup_status";
import { ActionForm } from "@/components/action-form";
import { Button } from "@/components/ui/button";
import { projectHref } from "@/lib/project-route";

/** Asks an admin to look at the restored server, which waits for that. */
export function ConfirmRestore({ held: { restore, deletions } }: { readonly held: HeldRestore }) {
  const form = useForm(confirmRestore, { key: restore, initial: { restore } });
  return (
    <ActionForm form={form} fields={[form.fields.restore]}
      className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2.5 border-t border-warning/40 pt-2">
      <div className="flex min-w-0 flex-1 basis-64 flex-col gap-1.5">
        <p>Until you confirm that you looked, the server deploys, merges and deletes nothing by itself.</p>
        {deletions.length > 0 && (
          <p>
            It then deletes what someone wanted to delete before the backup:{" "}
            {deletions.map((path, index) => (
              <span key={path}>
                {index > 0 && ", "}
                <a href={projectHref(path, "/settings")} className="wrap-anywhere text-accent link-underline">{path}</a>
              </span>
            ))}
          </p>
        )}
        <FormErrors form={form} />
      </div>
      <Button type="submit" variant="secondary" size="sm" disabled={form.pending}>I have looked</Button>
    </ActionForm>
  );
}
