"use client";

import type { ReactNode } from "react";
import { FormErrors, useField, useForm } from "@treatjs/react";
import { changeCollaboratorRole, inviteCollaborator, removeCollaborator, type Collaborator, type CollaboratorSettings } from "$/collaborators";
import type { ProjectRole } from "$/enums";
import { FieldIssues } from "@/components/field-issues";
import { HiddenFields } from "@/components/hidden-fields";
import { SettingsSection } from "@/components/settings-nav";
import { siteLinks } from "@/components/shell/links";
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle, AlertDialogTrigger } from "@/components/ui/alert-dialog";
import { Avatar, AvatarFallback, AvatarImage } from "@/components/ui/avatar";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { initial } from "@/lib/format";
import { roleNames } from "@/lib/project-roles";

/** The Collaborators section of the project settings. Only project admins can change the list. */
export function CollaboratorsSection({ path, settings }: { path: string; settings: CollaboratorSettings }) {
  const { projectId, owner, people, canManage } = settings;
  return (
    <SettingsSection id="collaborators" title="Collaborators" description={
      <p className="text-caption text-muted-foreground">
        Contributors can see the project when it is private. Maintainers can also change its settings. Admins can also change trunk rules, visibility, and this list.
        {!canManage && " Only project admins can change who is here."}
      </p>
    }>
      {canManage && <InviteForm key={people.length} path={path} projectId={projectId} />}
      <ul aria-label="Collaborators" className="divide-y rounded-md border">
        {owner && <Person person={owner}><Badge size="sm">Owner</Badge></Person>}
        {people.map((person) => (
          <Person key={person.id} person={person} pending={person.pendingInvite}>
            {canManage ? (
              <>
                <RoleForm key={person.role} path={path} projectId={projectId} person={person} />
                <Remove path={path} projectId={projectId} person={person} />
              </>
            ) : <Badge size="sm">{roleNames[person.role]}</Badge>}
          </Person>
        ))}
        {!owner && people.length === 0 && <li className="p-3.5 text-caption text-muted-foreground">No one yet. Server admins can always open the project.</li>}
      </ul>
    </SettingsSection>
  );
}

function Person({ person, pending = false, children }: {
  person: Pick<Collaborator, "username" | "displayName" | "avatarUrl">;
  pending?: boolean;
  children: ReactNode;
}) {
  const name = person.displayName || person.username;
  return (
    <li className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2.5 px-3.5 py-3">
      <div className="flex min-w-0 items-center gap-2.5">
        <Avatar aria-hidden>
          {person.avatarUrl && <AvatarImage src={person.avatarUrl} alt="" />}
          <AvatarFallback className="font-display font-normal">{initial(name)}</AvatarFallback>
        </Avatar>
        <div className="min-w-0">
          <div className="flex flex-wrap items-center gap-2">
            <a href={siteLinks.profile(person.username)} className="focus-ring wrap-anywhere rounded-sm text-label font-bold hover:underline">{name}</a>
            {pending && <Badge size="sm">Invited</Badge>}
          </div>
          <p className="wrap-anywhere text-caption text-muted-foreground">@{person.username}</p>
        </div>
      </div>
      <div className="flex flex-wrap items-center gap-2">{children}</div>
    </li>
  );
}

function RoleSelect({ id, label, value, disabled, onChange }: {
  id: string;
  label: string;
  value: string;
  disabled: boolean;
  onChange: (role: ProjectRole) => void;
}) {
  return (
    <Select<string> items={roleNames} value={value} disabled={disabled} onValueChange={(next) => {
      if (next !== null && next in roleNames) onChange(next as ProjectRole);
    }}>
      <SelectTrigger id={id} aria-label={label} fit="widest"><SelectValue /></SelectTrigger>
      <SelectContent>
        {Object.entries(roleNames).map(([role, name]) => <SelectItem key={role} value={role}>{name}</SelectItem>)}
      </SelectContent>
    </Select>
  );
}

function InviteForm({ path, projectId }: { path: string; projectId: string }) {
  const form = useForm(inviteCollaborator, { initial: { path, projectId, username: "", role: "contributor" } });
  const username = useField(form.fields.username);
  const role = useField(form.fields.role);
  return (
    <form {...form.props} className="flex flex-col gap-1.5">
      {form.hidden}
      <HiddenFields fields={[form.fields.path, form.fields.projectId, form.fields.role]} />
      <label htmlFor={username.id} className="text-caption font-semibold">Invite by username</label>
      <div className="flex flex-wrap items-start gap-2">
        <Input {...username.input({ required: true, placeholder: "@octocat", autoComplete: "off", autoCapitalize: "none", spellCheck: false })} className="min-w-40 flex-1" />
        <RoleSelect id={`${role.id}-trigger`} label="Role" value={role.value} disabled={form.pending} onChange={(next) => role.set(next)} />
        <Button type="submit" disabled={form.pending}>Invite</Button>
      </div>
      <FieldIssues field={username} />
      <FormErrors form={form} />
      <p className="text-caption text-muted-foreground">They need an account here, and accept the invite on their home page. Shelter sends no email.</p>
    </form>
  );
}

function RoleForm({ path, projectId, person }: { path: string; projectId: string; person: Collaborator }) {
  const form = useForm(changeCollaboratorRole, { key: person.id, initial: { path, projectId, collaboratorId: person.id, role: person.role } });
  const role = useField(form.fields.role);
  return (
    <form {...form.props} className="flex flex-wrap items-center gap-2">
      {form.hidden}
      <HiddenFields fields={[form.fields.path, form.fields.projectId, form.fields.collaboratorId, form.fields.role]} />
      <RoleSelect id={`${role.id}-trigger`} label={`Role of @${person.username}`} value={role.value} disabled={form.pending} onChange={(next) => role.set(next)} />
      {role.value !== person.role && <Button type="submit" disabled={form.pending} aria-label={`Save the role of @${person.username}`}>Save</Button>}
      <FormErrors form={form} />
    </form>
  );
}

function Remove({ path, projectId, person }: { path: string; projectId: string; person: Collaborator }) {
  const form = useForm(removeCollaborator, { key: person.id, initial: { path, projectId, collaboratorId: person.id } });
  const { username, pendingInvite } = person;
  return (
    <AlertDialog>
      <AlertDialogTrigger render={<Button variant="secondary" className="text-destructive" aria-label={pendingInvite ? `Cancel the invite of @${username}` : `Remove @${username}`} />}>
        {pendingInvite ? "Cancel invite…" : "Remove…"}
      </AlertDialogTrigger>
      <AlertDialogContent>
        <form {...form.props} className="flex flex-col gap-3.5">
          {form.hidden}
          <HiddenFields fields={[form.fields.path, form.fields.projectId, form.fields.collaboratorId]} />
          <AlertDialogHeader>
            <AlertDialogTitle>{pendingInvite ? `Cancel the invite of @${username}?` : `Remove @${username}?`}</AlertDialogTitle>
            <AlertDialogDescription>
              {pendingInvite
                ? "They can no longer accept it. You can invite them again."
                : "They lose their role, and can’t open the project while it is private. They are unassigned from its open issues. Their work stays, and so do clones they already have."}
            </AlertDialogDescription>
          </AlertDialogHeader>
          <FormErrors form={form} />
          <AlertDialogFooter>
            <AlertDialogCancel disabled={form.pending}>Keep</AlertDialogCancel>
            <AlertDialogAction type="submit" disabled={form.pending}>{pendingInvite ? "Cancel invite" : "Remove"}</AlertDialogAction>
          </AlertDialogFooter>
        </form>
      </AlertDialogContent>
    </AlertDialog>
  );
}
