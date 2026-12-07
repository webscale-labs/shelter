"use client";

import { FieldErrors, FormErrors, useField, useForm } from "@treatjs/react";
import type { CurrentUser } from "$/auth";
import { editProfile } from "$/profiles";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { SettingsSection } from "@/components/settings-nav";
import { Field, FieldError } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";

export function ProfileSettingsForm({ user }: { user: CurrentUser }) {
  const form = useForm(editProfile, { initial: { displayName: user.displayName, bio: user.bio } });
  const displayName = useField(form.fields.displayName);
  const bio = useField(form.fields.bio);
  const label = "text-caption font-semibold";

  return (
    <SettingsSection id="profile" title="Profile"
      badge={<Badge size="sm" tone={user.isAdmin ? "accent" : "neutral"} className="font-normal">{user.isAdmin ? "Server admin" : "Member"}</Badge>}
      description={
        <p className="text-caption text-muted-foreground">
          Your display name and bio are visible to signed-in members. GitHub manages your username, avatar, and private email.
        </p>
      }>
      <form {...form.props} className="grid min-w-0 gap-3.5">
        {form.hidden}
        <div className="grid gap-3.5 md:grid-cols-2">
          <Field>
            <label htmlFor={displayName.id} className={label}>Display name</label>
            <Input {...displayName.input({ required: true, maxLength: 80 })} />
            <FieldError>{displayName.issues.length > 0 && <FieldErrors field={displayName} />}</FieldError>
          </Field>
          <Field>
            <label htmlFor="profile-username" className={label}>Username</label>
            <Input id="profile-username" value={user.username} readOnly />
          </Field>
        </div>
        <Field>
          <label htmlFor="profile-email" className={label}>Email</label>
          <Input id="profile-email" type="email" value={user.email} readOnly />
        </Field>
        <Field>
          <label htmlFor={bio.id} className={label}>Bio</label>
          <Textarea {...bio.textarea({ maxLength: 500, rows: 3 })} />
          <FieldError>{bio.issues.length > 0 && <FieldErrors field={bio} />}</FieldError>
        </Field>
        <FormErrors form={form} />
        <Button type="submit" className="justify-self-end" disabled={form.pending}>Save profile</Button>
      </form>
    </SettingsSection>
  );
}
