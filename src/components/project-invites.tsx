"use client";

import { FormErrors, useForm } from "@treatjs/react";
import { answerProjectInvite, type ProjectInvite } from "$/collaborators";
import { HiddenFields } from "@/components/hidden-fields";
import { Time } from "@/components/time";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { roleNames } from "@/lib/project-roles";

/** The project invites that wait for the viewer's answer; nothing without any. */
export function ProjectInvites({ invites }: { invites: ProjectInvite[] }) {
  if (invites.length === 0) return null;
  return (
    <Card size="sm" className="gap-2.5 p-3.5">
      <CardHeader className="p-0"><CardTitle>Project invites</CardTitle></CardHeader>
      <CardContent className="p-0">
        <ul aria-label="Project invites" className="divide-y border-t">
          {invites.map((invite) => (
            <li key={invite.id} className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2.5 pt-3 not-last:pb-3">
              <div className="min-w-0">
                <p className="wrap-anywhere text-label font-bold">{invite.path}</p>
                <p className="text-caption text-muted-foreground">{roleNames[invite.role]} · invited <Time value={invite.createdAt} format="date" /></p>
              </div>
              <div className="flex items-center gap-2">
                <Answer invite={invite} accept={false} />
                <Answer invite={invite} accept />
              </div>
            </li>
          ))}
        </ul>
      </CardContent>
    </Card>
  );
}

function Answer({ invite, accept }: { invite: ProjectInvite; accept: boolean }) {
  const form = useForm(answerProjectInvite, { key: `${invite.id}:${accept}`, initial: { inviteId: invite.id, accept } });
  const label = accept ? "Accept" : "Decline";
  return (
    <form {...form.props}>
      {form.hidden}
      <HiddenFields fields={[form.fields.inviteId]} checks={[form.fields.accept]} />
      <Button type="submit" variant={accept ? undefined : "secondary"} disabled={form.pending} aria-label={`${label} the invite to ${invite.path}`}>{label}</Button>
      <FormErrors form={form} />
    </form>
  );
}
