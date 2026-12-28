"use client";

import { FormErrors, useForm } from "@treatjs/react";
import { leaveProject } from "$/collaborators";

import { ActionForm } from "@/components/action-form";
import { AlertDialog, AlertDialogAction, AlertDialogContent, AlertDialogFooter, AlertDialogHeader } from "@/components/ui/alert-dialog";
import { shownElements } from "@/lib/utils";

/** The button of the header whose menu opened the dialog: the project's •••, or on phones the ☰. */
function shownMenu(): HTMLElement | null {
  return shownElements("[data-project-menu]")[0] ?? shownElements("[data-account-menu]")[0] ?? null;
}

/** Asks a collaborator whether to leave the project at `path`. */
export function LeaveProjectDialog({ path, projectId, open, onOpenChange }: {
  path: string;
  projectId: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const form = useForm(leaveProject, { initial: { path, projectId } });
  return (
    <AlertDialog open={open} onOpenChange={(next) => { if (!form.pending) onOpenChange(next); }}>
      <AlertDialogContent finalFocus={() => shownMenu() ?? true}>
        <ActionForm form={form} fields={[form.fields.path, form.fields.projectId]} className="flex flex-col gap-3.5">
          <AlertDialogHeader title={`Leave ${path}?`}>
            You lose your role, and can’t open the project while it is private. Your work stays, but you are unassigned from its open issues. Only a project admin can invite you again.
          </AlertDialogHeader>
          <FormErrors form={form} />
          <AlertDialogFooter cancel="Stay" pending={form.pending}>
            <AlertDialogAction type="submit" disabled={form.pending}>Leave project</AlertDialogAction>
          </AlertDialogFooter>
        </ActionForm>
      </AlertDialogContent>
    </AlertDialog>
  );
}
