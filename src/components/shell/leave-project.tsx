"use client";

import { FormErrors, useForm } from "@treatjs/react";
import { leaveProject } from "$/collaborators";

import { HiddenFields } from "@/components/hidden-fields";
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from "@/components/ui/alert-dialog";

/** The button of the header whose menu opened the dialog: the project's •••, or on phones the ☰. */
function shownMenu(): HTMLElement | null {
  const shown = (selector: string) =>
    Array.from(document.querySelectorAll<HTMLElement>(selector)).find((button) => button.getClientRects().length > 0) ?? null;
  return shown("[data-project-menu]") ?? shown("[data-account-menu]");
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
        <form {...form.props} className="flex flex-col gap-3.5">
          {form.hidden}
          <HiddenFields fields={[form.fields.path, form.fields.projectId]} />
          <AlertDialogHeader>
            <AlertDialogTitle>Leave {path}?</AlertDialogTitle>
            <AlertDialogDescription>
              You lose your role, and can’t open the project while it is private. Your work stays, but you are unassigned from its open issues. Only a project admin can invite you again.
            </AlertDialogDescription>
          </AlertDialogHeader>
          <FormErrors form={form} />
          <AlertDialogFooter>
            <AlertDialogCancel disabled={form.pending}>Stay</AlertDialogCancel>
            <AlertDialogAction type="submit" disabled={form.pending}>Leave project</AlertDialogAction>
          </AlertDialogFooter>
        </form>
      </AlertDialogContent>
    </AlertDialog>
  );
}
