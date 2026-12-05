"use client";

import { FieldErrors, FormErrors, useField, useForm } from "@treatjs/vite/forms";
import { createInvite, revokeInvite, type ServerInviteSummary } from "$/auth";
import { Avatar, AvatarFallback } from "@/components/ui/avatar";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { Field, FieldError } from "@/components/ui/field";
import { Input } from "@/components/ui/input";

function RevokeInviteButton({ inviteId }: { readonly inviteId: string }) {
  const form = useForm(revokeInvite, { initial: { inviteId } });
  const idField = useField(form.fields.inviteId);

  return (
    <form {...form.props}>
      {form.hidden}
      <input {...idField.input({ type: "hidden" })} />
      <Button type="submit" variant="secondary" size="sm">
        Revoke
      </Button>
    </form>
  );
}

export function AdminInvites({
  initialInvites,
}: {
  readonly initialInvites: ServerInviteSummary[];
}) {
  const form = useForm(createInvite, { initial: { githubLogin: "" } });
  const loginField = useField(form.fields.githubLogin);

  const pending = initialInvites.filter((invite) => !invite.acceptedAt);
  const accepted = initialInvites.filter((invite) => Boolean(invite.acceptedAt));

  return (
    <div className="flex flex-col items-start gap-4 lg:flex-row">
      <section className="flex w-full min-w-0 flex-1 flex-col gap-3">
        <p className="text-[11px] font-semibold tracking-wide text-muted-foreground uppercase">
          Contributor invites · {pending.length} pending
        </p>

        {initialInvites.length === 0 ? (
          <Card className="border-dashed px-4 py-8 text-center text-caption text-muted-foreground">
            No invites yet. Add a contributor&apos;s GitHub username from the panel on the right.
          </Card>
        ) : (
          <div className="flex flex-col gap-3">
            {initialInvites.map((invite) => {
              const initial = invite.githubLogin.slice(0, 1).toUpperCase() || "?";
              return (
                <Card key={invite.id} className="gap-2.5 px-4 py-3.5">
                  <div className="flex items-center gap-2.5">
                    <Avatar size="sm">
                      <AvatarFallback>{initial}</AvatarFallback>
                    </Avatar>
                    <div className="flex min-w-0 flex-1 flex-col gap-0.5">
                      <span className="truncate font-mono text-label font-semibold text-foreground">
                        @{invite.githubLogin}
                      </span>
                      <span className="text-caption text-muted-foreground">
                        Invited{" "}
                        <time dateTime={invite.createdAt} suppressHydrationWarning>
                          {new Date(invite.createdAt).toLocaleString()}
                        </time>
                        {invite.acceptedAt && (
                          <>
                            {" "}
                            · accepted{" "}
                            <time dateTime={invite.acceptedAt} suppressHydrationWarning>
                              {new Date(invite.acceptedAt).toLocaleString()}
                            </time>
                          </>
                        )}
                      </span>
                    </div>
                    <Badge tone={invite.acceptedAt ? "success" : "neutral"} size="sm">
                      {invite.acceptedAt ? "Accepted" : "Pending"}
                    </Badge>
                    {!invite.acceptedAt && <RevokeInviteButton inviteId={invite.id} />}
                  </div>
                </Card>
              );
            })}
          </div>
        )}
      </section>

      <aside className="flex w-full shrink-0 flex-col gap-3 lg:w-[340px]">
        <Card size="sm" className="gap-2.5 p-3.5">
          <CardHeader className="p-0">
            <CardTitle>Invite a contributor</CardTitle>
          </CardHeader>
          <CardContent className="p-0">
            <form {...form.props} className="flex flex-col gap-2.5">
              {form.hidden}
              <Field>
                <Input
                  {...loginField.input({
                    type: "text",
                    placeholder: "GitHub username (e.g. octocat)",
                  })}
                />
                {/* treat's list carries the `${id}-errors` ID that the input's aria-describedby names.
                    FieldError keeps the last list while it collapses; each view holds its own issues. */}
                <FieldError>
                  {loginField.issues.length > 0 && (
                    <FieldErrors
                      field={loginField}
                      className={
                        loginField.issues.length > 1
                          ? "flex list-disc flex-col gap-0.5 ps-4"
                          : undefined
                      }
                    />
                  )}
                </FieldError>
              </Field>
              <FormErrors form={form} />
              <Button type="submit" variant="primary" className="w-full">
                Approve &amp; invite
              </Button>
            </form>
          </CardContent>
        </Card>

        <Card size="sm" className="gap-2 p-3.5">
          <CardHeader className="p-0">
            <CardTitle>Summary</CardTitle>
          </CardHeader>
          <CardContent className="flex flex-col gap-1.5 p-0 text-caption">
            <div className="flex items-center justify-between gap-2">
              <span className="text-muted-foreground">Pending invites</span>
              <span className="font-mono font-semibold text-foreground">{pending.length}</span>
            </div>
            <div className="flex items-center justify-between gap-2">
              <span className="text-muted-foreground">Accepted invites</span>
              <span className="font-mono font-semibold text-foreground">{accepted.length}</span>
            </div>
            <div className="flex items-center justify-between gap-2">
              <span className="text-muted-foreground">Total invites</span>
              <span className="font-mono font-semibold text-foreground">
                {initialInvites.length}
              </span>
            </div>
          </CardContent>
        </Card>
      </aside>
    </div>
  );
}
