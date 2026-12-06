"use client";

import { FieldErrors, FormErrors, useField, useForm } from "@treatjs/react";
import { createInvite, revokeInvite, type ContributorAdmin, type ServerInviteSummary } from "$/auth";
import { siteLinks } from "@/components/shell/links";
import { Avatar, AvatarFallback, AvatarImage } from "@/components/ui/avatar";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { DropdownMenu, DropdownMenuContent, DropdownMenuLinkItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Field, FieldError } from "@/components/ui/field";
import { Input } from "@/components/ui/input";

const month = new Intl.DateTimeFormat("en", { month: "short", year: "numeric", timeZone: "UTC" });
const day = new Intl.DateTimeFormat("en", { dateStyle: "medium", timeZone: "UTC" });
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
        <PanelHeading title="Pending invites" description="These GitHub users can join. Revoking an invite removes their access to sign up." />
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
        <PanelHeading title="People" description="Everyone with an account on this server." />
        <div>
          <div aria-hidden className={`${headings} ${peopleColumns}`}>
            <span>Name</span><span>GitHub</span><span>Role</span><span>Joined</span>
          </div>
          <ul aria-label="People" className="divide-y border-t">
            {people.map(({ username, displayName, avatarUrl, isAdmin, createdAt }) => {
              const name = displayName || username;
              const profile = siteLinks.profile(username);
              return (
                <li key={username} className={`grid grid-cols-[minmax(0,1fr)_auto_auto] items-center gap-2.5 py-3 md:gap-4 ${peopleColumns}`}>
                  <div className="flex min-w-0 items-center gap-2.5">
                    <Avatar aria-hidden>
                      {avatarUrl && <AvatarImage src={avatarUrl} alt="" />}
                      <AvatarFallback className="font-display font-normal">{name[Symbol.iterator]().next().value}</AvatarFallback>
                    </Avatar>
                    <div className="min-w-0">
                      <a href={profile} className="focus-ring wrap-anywhere rounded-sm text-label font-bold hover:underline">{name}</a>
                      <p className={`wrap-anywhere md:hidden ${muted}`}>
                        @{username} · joined <DateLabel value={createdAt} format={month} />
                      </p>
                    </div>
                  </div>
                  <span className={`hidden wrap-anywhere md:block ${muted}`} aria-label={`GitHub username: ${username}`}>@{username}</span>
                  <Badge tone={isAdmin ? "accent" : "neutral"} size="sm" className="h-4 px-1.5">
                    {isAdmin ? "Admin" : "Contributor"}
                  </Badge>
                  <span className={`hidden md:block ${muted}`}>
                    <span className="sr-only">Joined </span><DateLabel value={createdAt} format={month} />
                  </span>
                  <DropdownMenu>
                    <DropdownMenuTrigger render={<Button variant="secondary" size="icon-sm" aria-label={`Actions for @${username}`} />}>
                      <span aria-hidden>⋯</span>
                    </DropdownMenuTrigger>
                    <DropdownMenuContent align="end">
                      <DropdownMenuLinkItem href={profile}>View profile</DropdownMenuLinkItem>
                    </DropdownMenuContent>
                  </DropdownMenu>
                </li>
              );
            })}
          </ul>
        </div>
      </Card>
      <aside className="rounded-md border bg-secondary p-3.5 text-caption md:bg-transparent">
        Contributors can push bookmarks, open proposals, and file issues. Project rules determine who can merge into trunk.
      </aside>
    </div>
  );
}

function InviteContributor() {
  const form = useForm(createInvite, { initial: { githubLogin: "" } });
  const loginField = useField(form.fields.githubLogin);
  return (
    <Card className={panel}>
      <PanelHeading title="Invite a contributor" description="Accounts are invite-only. Invitees sign in with GitHub and join as contributors." />
      <form {...form.props} className="grid min-w-0 gap-3.5">
        {form.hidden}
        <Field className="md:max-w-[50%]">
          <label htmlFor={loginField.id} className="text-caption font-bold">GitHub username</label>
          <Input {...loginField.input({ required: true, placeholder: "@octocat", autoComplete: "off", spellCheck: false })} className="bg-background" />
          <FieldError>{loginField.issues.length > 0 && <FieldErrors field={loginField} />}</FieldError>
        </Field>
        <FormErrors form={form} />
        <div className="flex flex-col gap-2 md:flex-row md:items-center md:justify-between">
          <p className={muted}>Ask them to sign in with the invited username. Shelter sends no email.</p>
          <Button type="submit" size="sm" className="max-md:h-9 max-md:text-label" disabled={form.pending}>Invite contributor</Button>
        </div>
      </form>
    </Card>
  );
}

function PendingInvite({ invite }: { invite: ServerInviteSummary }) {
  const { id, githubLogin, invitedBy, createdAt } = invite;
  const form = useForm(revokeInvite, { key: id, initial: { inviteId: id } });
  const idField = useField(form.fields.inviteId);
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
          <span className="md:sr-only">on </span><DateLabel value={createdAt} format={day} />
        </span>
      </div>
      <form {...form.props} className="mt-1 md:mt-0">
        {form.hidden}
        <input {...idField.input({ type: "hidden" })} />
        <Button type="submit" variant="secondary" className="w-full text-destructive" aria-label={`Revoke invite for @${githubLogin}`} disabled={form.pending}>
          Revoke
        </Button>
        <FormErrors form={form} />
      </form>
    </li>
  );
}

function PanelHeading({ title, description }: { title: string; description: string }) {
  return (
    <div className="grid gap-[3px]">
      <h2 className="text-body font-bold">{title}</h2>
      <p className={muted}>{description}</p>
    </div>
  );
}

function DateLabel({ value, format }: { value: string; format: Intl.DateTimeFormat }) {
  return <time dateTime={value}>{format.format(new Date(value))}</time>;
}
