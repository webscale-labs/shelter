"use client";

import { useState } from "react";
import { FormErrors, useField, useForm } from "@treatjs/react";
import { type AccountChange, changeAccount } from "$/accounts";
import { createInvite, revokeInvite, type ContributorAdmin, type ContributorSummary, type ServerInviteSummary } from "$/auth";
import { HiddenFields } from "@/components/hidden-fields";
import { FieldIssues } from "@/components/field-issues";
import { siteLinks } from "@/components/shell/links";
import { Time } from "@/components/time";
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from "@/components/ui/alert-dialog";
import { Avatar, AvatarFallback, AvatarImage } from "@/components/ui/avatar";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuLinkItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { initial } from "@/lib/format";

const muted = "text-caption text-muted-foreground";
const headings = `${muted} hidden items-center gap-4 pb-2 uppercase md:grid`;
const inviteColumns = "md:grid-cols-[minmax(0,220px)_minmax(0,160px)_minmax(0,1fr)_auto]";
const peopleColumns = "md:grid-cols-[minmax(0,264px)_minmax(0,160px)_minmax(0,120px)_minmax(0,1fr)_auto]";
const panel = "gap-3.5 p-3.5 md:p-[18px]";

export function AdminInvites({ pendingInvites, people }: ContributorAdmin) {
  return (
    <div className="flex min-w-0 flex-col gap-3.5 md:gap-4">
      <InviteContributor />
      <Card className={panel}>
        <PanelHeading title="Pending invites" />
        {pendingInvites.length === 0 ? <p className={`${muted} border-t pt-3`}>No pending invites.</p> : (
          <div>
            <div aria-hidden className={`${headings} ${inviteColumns}`}>
              <span>Who</span><span>Invited by</span><span>Invited on</span>
            </div>
            <ul aria-label="Pending invites" className="divide-y border-t">
              {pendingInvites.map((invite) => <PendingInvite key={invite.id} invite={invite} />)}
            </ul>
          </div>
        )}
      </Card>
      <Card className={panel}>
        <PanelHeading title="People" />
        <div>
          <div aria-hidden className={`${headings} ${peopleColumns}`}>
            <span>Name</span><span>GitHub</span><span>Role</span><span>Joined</span>
          </div>
          <ul aria-label="People" className="divide-y border-t">
            {people.map((person) => {
              const { id, username, displayName, avatarUrl, isAdmin, banned, createdAt } = person;
              const name = displayName || username;
              const profile = siteLinks.profile(username);
              return (
                <li key={id} className={`grid grid-cols-[minmax(0,1fr)_auto_auto] items-center gap-2.5 py-3 md:gap-4 ${peopleColumns}`}>
                  <div className="flex min-w-0 items-center gap-2.5">
                    <Avatar aria-hidden>
                      {avatarUrl && <AvatarImage src={avatarUrl} alt="" />}
                      <AvatarFallback className="font-display font-normal">{initial(name)}</AvatarFallback>
                    </Avatar>
                    <div className="min-w-0">
                      <a href={profile} className="focus-ring wrap-anywhere rounded-sm text-label font-bold hover:underline">{name}</a>
                      <p className={`wrap-anywhere md:hidden ${muted}`}>
                        @{username} · joined <Time value={createdAt} format="month" />
                      </p>
                    </div>
                  </div>
                  <span className={`hidden wrap-anywhere md:block ${muted}`} aria-label={`GitHub username: ${username}`}>@{username}</span>
                  <Badge tone={banned ? "danger" : isAdmin ? "accent" : "neutral"} size="sm" className="h-4 px-1.5">
                    {banned ? "Banned" : isAdmin ? "Admin" : "Contributor"}
                  </Badge>
                  <span className={`hidden md:block ${muted}`}>
                    <span className="sr-only">Joined </span><Time value={createdAt} format="month" />
                  </span>
                  <PersonActions person={person} />
                </li>
              );
            })}
          </ul>
        </div>
      </Card>
    </div>
  );
}

const CHANGES: Record<AccountChange, { item: string; title: string; text: string; action: string }> = {
  ban: {
    item: "Ban…", title: "Ban", action: "Ban",
    text: "Signs them out everywhere and ends their API tokens, runners, and CI runs. Their signatures and approvals stop counting.",
  },
  unban: {
    item: "Lift ban…", title: "Lift the ban of", action: "Lift ban",
    text: "They can sign in again. Their signatures, approvals, and runners count again.",
  },
  make_admin: {
    item: "Make admin…", title: "Make an admin of", action: "Make admin",
    text: "Admins manage this server and every project on it, private ones too.",
  },
  remove_admin: {
    item: "Remove admin role…", title: "Remove the admin role of", action: "Remove role",
    text: "They keep their account and their own projects.",
  },
};

function PersonActions({ person }: { person: ContributorSummary }) {
  const { username, isAdmin, banned, you } = person;
  const [change, setChange] = useState<AccountChange | null>(null);
  const offered: AccountChange[] = [isAdmin ? "remove_admin" : "make_admin"];
  if (banned) offered.push("unban");
  else if (!you) offered.push("ban");
  return (
    <>
      <DropdownMenu>
        <DropdownMenuTrigger render={<Button variant="secondary" size="icon-sm" aria-label={`Actions for @${username}`} />}>
          <span aria-hidden>⋯</span>
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end">
          <DropdownMenuLinkItem href={siteLinks.profile(username)}>View profile</DropdownMenuLinkItem>
          {offered.map((option) => (
            <DropdownMenuItem key={option} onClick={() => setChange(option)}>{CHANGES[option].item}</DropdownMenuItem>
          ))}
        </DropdownMenuContent>
      </DropdownMenu>
      <AlertDialog open={change !== null} onOpenChange={(open) => {
        if (!open) setChange(null);
      }}>
        <AlertDialogContent>
          {change !== null && <ChangeAccount key={change} person={person} change={change} onDone={() => setChange(null)} />}
        </AlertDialogContent>
      </AlertDialog>
    </>
  );
}

function ChangeAccount({ person, change, onDone }: { person: ContributorSummary; change: AccountChange; onDone: () => void }) {
  const form = useForm(changeAccount, { key: `${person.id}:${change}`, initial: { userId: person.id, change } });
  const { title, text, action } = CHANGES[change];
  return (
    <form {...form.props} className="flex flex-col gap-3.5" onSubmit={(event) => {
      event.preventDefault();
      void form.submit().then((outcome) => {
        if (outcome.type === "redirect") onDone();
      });
    }}>
      {form.hidden}
      <HiddenFields fields={[form.fields.userId, form.fields.change]} />
      <AlertDialogHeader>
        <AlertDialogTitle>{title} @{person.username}?</AlertDialogTitle>
        <AlertDialogDescription>{text}</AlertDialogDescription>
      </AlertDialogHeader>
      <FormErrors form={form} className="text-caption" />
      <AlertDialogFooter>
        <AlertDialogCancel disabled={form.pending}>Cancel</AlertDialogCancel>
        <AlertDialogAction type="submit" variant={change === "unban" || change === "make_admin" ? "primary" : "destructive"} disabled={form.pending}>
          {action}
        </AlertDialogAction>
      </AlertDialogFooter>
    </form>
  );
}

function InviteContributor() {
  const form = useForm(createInvite, { initial: { githubLogin: "" } });
  const loginField = useField(form.fields.githubLogin);
  return (
    <Card className={panel}>
      <PanelHeading title="Invite a contributor" />
      <form {...form.props} className="grid min-w-0 gap-3.5">
        {form.hidden}
        <Field className="md:max-w-[50%]">
          <label htmlFor={loginField.id} className="text-caption font-bold">GitHub username</label>
          <Input {...loginField.input({ required: true, placeholder: "@octocat", autoComplete: "off", spellCheck: false })} className="bg-background" />
          <FieldIssues field={loginField} />
        </Field>
        <FormErrors form={form} />
        <div className="flex flex-col gap-2 md:flex-row md:items-center md:justify-between">
          <p className={muted}>They sign in with this GitHub account. Shelter sends no email.</p>
          <Button type="submit" size="sm" className="max-md:h-9 max-md:text-label" disabled={form.pending}>Invite contributor</Button>
        </div>
      </form>
    </Card>
  );
}

function PendingInvite({ invite }: { invite: ServerInviteSummary }) {
  const { id, githubLogin, invitedBy, createdAt } = invite;
  const form = useForm(revokeInvite, { key: id, initial: { inviteId: id } });
  const inviter = invitedBy ? (
    <a href={siteLinks.profile(invitedBy)} className="focus-ring wrap-anywhere rounded-sm hover:underline">@{invitedBy}</a>
  ) : "Unknown";
  return (
    <li className={`grid min-w-0 items-center gap-1.5 py-3 md:gap-4 ${inviteColumns}`}>
      <span className="wrap-anywhere text-label font-bold">@{githubLogin}</span>
      <div className="flex flex-wrap items-baseline gap-x-1 md:contents">
        <span className="min-w-0 text-caption text-muted-foreground md:text-label md:text-foreground">
          <span className="md:sr-only">Invited by </span>{inviter}
        </span>
        <span className={muted}>
          <span aria-hidden className="md:hidden">· </span>
          <span className="md:sr-only">on </span><Time value={createdAt} format="date" />
        </span>
      </div>
      <form {...form.props} className="mt-1 md:mt-0">
        {form.hidden}
        <HiddenFields fields={[form.fields.inviteId]} />
        <Button type="submit" variant="secondary" className="w-full text-destructive" aria-label={`Revoke invite for @${githubLogin}`} disabled={form.pending}>
          Revoke
        </Button>
        <FormErrors form={form} />
      </form>
    </li>
  );
}

function PanelHeading({ title }: { title: string }) {
  return <h2 className="text-body font-bold">{title}</h2>;
}
