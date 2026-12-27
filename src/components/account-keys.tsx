"use client";

import * as React from "react";
import { TreatServerError } from "@treatjs/client";
import { FormErrors, useField, useForm } from "@treatjs/react";
import { addSigningKey, removeSigningKey, signingKeyChallenge, type SigningKeySummary } from "$/signing_keys";
import { type ApiTokenSummary, type CreatedApiToken, createApiToken, revokeApiToken } from "$/tokens";
import { HiddenFields } from "@/components/hidden-fields";
import { EmptyNote } from "@/components/empty-state";
import { FieldIssues } from "@/components/field-issues";
import { errorMessage } from "@/components/problem";
import { GitHubSignInForm } from "@/components/github-sign-in-form";
import { siteLinks } from "@/components/shell/links";
import { Time } from "@/components/time";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { SettingsSection } from "@/components/settings-nav";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Snippet } from "@/components/ui/snippet";
import { Textarea } from "@/components/ui/textarea";
import { cn } from "@/lib/utils";

/** Asks for a fresh sign-in, which comes back to `next`. */
function ReauthNotice({ action, next }: { readonly action: string; readonly next: string }) {
  return (
    <div className="flex flex-col gap-2.5 rounded-md border border-border bg-card-muted px-3 py-2.5">
      <p className="text-caption text-foreground">
        To {action}, sign in again: your last sign-in is too old for this.
      </p>
      <GitHubSignInForm next={next} />
    </div>
  );
}

/** The signed-in user's API tokens: create one (shown once), list, and revoke. */
export function ApiTokensSection({ tokens }: { readonly tokens: ApiTokenSummary[] }) {
  const form = useForm(createApiToken, { initial: { name: "" } });
  const name = useField(form.fields.name);
  const [created, setCreated] = React.useState<CreatedApiToken | null>(null);
  const [reauth, setReauth] = React.useState(false);

  return (
    <SettingsSection id="api-tokens" title="API tokens" description={
      <p className="text-caption text-muted-foreground">
        Tokens let <code className="font-mono">shl</code>, <code className="font-mono">git</code>, and scripts act as
        you. Send one as <code className="font-mono">Authorization: Bearer &lt;token&gt;</code>, or as the password of
        Git’s HTTP sign-in. Each lasts 90 days. Manage device sign-ins in{" "}
        <a href={siteLinks.sessions} className="text-accent link-underline">Sessions</a>.
      </p>
    }>

      {created && (
        <div role="status" className="flex flex-col gap-2 rounded-md border border-success bg-card-muted px-3 py-2.5">
          <p className="text-caption font-semibold text-foreground">
            Token “{created.summary.name}” created. Copy it now: it is shown only this once.
          </p>
          <Snippet className="w-full" copyButton="text">
            {created.token}
          </Snippet>
          <Button variant="ghost" size="sm" className="self-end" onClick={() => setCreated(null)}>
            Done
          </Button>
        </div>
      )}

      {reauth ? (
        <ReauthNotice action="create a token" next={siteLinks.keys} />
      ) : (
        <form
          {...form.props}
          className="flex flex-col gap-2"
          onSubmit={(event) => {
            event.preventDefault();
            void form.submit().then((outcome) => {
              if (outcome.type === "success") setCreated(outcome.result);
              else if (outcome.type === "error" && outcome.error instanceof TreatServerError && outcome.error.code === "reauth-required") setReauth(true);
            });
          }}
        >
          {form.hidden}
          <div className="flex flex-col gap-2 sm:flex-row">
            <Input {...name.input({ "aria-label": "Token name", placeholder: "Token name, e.g. laptop or CI", maxLength: 100 })} />
            <Button type="submit" disabled={form.pending} className="shrink-0">
              Create token
            </Button>
          </div>
          <FieldIssues field={name} />
          <FormErrors form={form} />
        </form>
      )}

      {tokens.length === 0 ? (
        <EmptyNote>No tokens yet.</EmptyNote>
      ) : (
        <ul className="divide-y overflow-hidden rounded-md border">
          {tokens.map((token) => (
            <TokenRow key={token.key} token={token} />
          ))}
        </ul>
      )}
    </SettingsSection>
  );
}

export function CliSessionsSection({ sessions }: { readonly sessions: ApiTokenSummary[] }) {
  return (
    <SettingsSection id="cli-sessions" title="CLI sessions" description={
      <p className="text-caption text-muted-foreground">
        Devices signed in with <code className="font-mono">shl auth login</code>.
      </p>
    }>
      {sessions.length === 0 ? (
        <EmptyNote>No active CLI sessions.</EmptyNote>
      ) : (
        <ul aria-label="CLI sessions" className="divide-y overflow-hidden rounded-md border">
          {sessions.map((session) => <TokenRow key={session.key} token={session} cli />)}
        </ul>
      )}
    </SettingsSection>
  );
}

function TokenRow({ token, cli = false }: { readonly token: ApiTokenSummary; cli?: boolean }) {
  const form = useForm(revokeApiToken, { key: token.key, initial: { key: token.key } });
  const keyPrefix = token.key.slice(0, 12);
  const label = cli ? "Sign out" : "Revoke";

  return (
    <li>
      <form {...form.props} className={cn("flex items-center gap-3 py-3", cli ? "px-3 md:px-3.5" : "flex-wrap px-3.5")}>
        {form.hidden}
        <HiddenFields fields={[form.fields.key]} />
        <div className="min-w-0 flex-1">
          <div className={cn("flex flex-col gap-0.5", cli && "gap-1 lg:flex-row lg:items-center lg:justify-between lg:gap-3")}>
            <span className={cn("min-w-0", cli ? "wrap-anywhere font-mono text-caption md:text-label" : "truncate text-label font-semibold")}>
              {token.name}{cli && ` · ${keyPrefix}`}
            </span>
            <span className="text-caption text-muted-foreground">
              {cli ? "Signed in " : "Created "}<Time value={token.createdAt} format="date" />
              {" · expires "}<Time value={token.expiresAt} format="date" />
              {!cli && <> · <span className="font-mono">{keyPrefix}</span></>}
            </span>
          </div>
          <FormErrors form={form} />
        </div>
        <Button type="submit" variant="secondary" size="sm" className={cn(cli && "md:h-8 md:text-label")} disabled={form.pending}
          aria-label={cli ? `Sign out CLI session ${keyPrefix}` : `Revoke ${token.name}`}>
          {label}
        </Button>
      </form>
    </li>
  );
}

/**
 * The signed-in user's SSH signing keys: list, add, remove, and how to sign with jj. Adding a key
 * needs a fresh sign-in (`fresh`), like creating a token.
 */
export function SigningKeysSection({
  signingKeys,
  fresh,
}: {
  readonly signingKeys: SigningKeySummary[];
  readonly fresh: boolean;
}) {
  return (
    <SettingsSection id="signing-keys" title="Signing keys" description={
      <p className="text-caption text-muted-foreground">
        Commits signed with these SSH keys show as signed by you.
      </p>
    }>

      {signingKeys.length === 0 ? (
        <EmptyNote>No signing keys yet.</EmptyNote>
      ) : (
        <ul className="divide-y overflow-hidden rounded-md border">
          {signingKeys.map((key) => (
            <li key={key.id} className="flex flex-wrap items-center gap-x-3 gap-y-1.5 px-3.5 py-3">
              <div className="flex min-w-0 flex-1 flex-col gap-0.5">
                <span className="flex min-w-0 items-center gap-2">
                  <span className="truncate text-label font-semibold">{key.title}</span>
                  <Badge size="sm" tone="outline" className="font-mono">
                    {key.keyType}
                  </Badge>
                </span>
                <span className="truncate font-mono text-caption text-muted-foreground">{key.fingerprint}</span>
                <span className="text-caption text-muted-foreground">Added <Time value={key.createdAt} format="date" /></span>
              </div>
              <RemoveSigningKeyButton id={key.id} title={key.title} />
            </li>
          ))}
        </ul>
      )}

      {!fresh ? (
        <ReauthNotice action="add a signing key" next={`${siteLinks.settings}#signing-keys`} />
      ) : (
        <AddSigningKey />
      )}

      <div className="flex flex-col gap-2 rounded-md border border-border bg-card-muted px-3 py-2.5">
        <p className="text-caption font-semibold text-foreground">Sign your changes with jj</p>
        <Snippet
          prompt
          className="w-full"
          lines={[
            "jj config set --user signing.backend ssh",
            "jj config set --user signing.key ~/.ssh/id_ed25519.pub",
            "# sign every change you author, or only when pushing:",
            "jj config set --user signing.behavior own",
            "jj config set --user git.sign-on-push true",
          ]}
        />
      </div>
    </SettingsSection>
  );
}

/** Adds a key: `shl key add`, or `ssh-keygen` and its output here. Both prove that the user holds the key. */
function AddSigningKey() {
  const [challenge, setChallenge] = React.useState<string | null>(null);
  const [error, setError] = React.useState<string | null>(null);
  const [busy, setBusy] = React.useState(false);

  const start = async () => {
    setBusy(true);
    setError(null);
    try {
      setChallenge(await signingKeyChallenge());
    } catch (err: unknown) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex flex-col gap-2.5">
      <h3 className="text-label font-semibold">Add a key</h3>
      <Snippet prompt className="w-full">
        shl key add ~/.ssh/id_ed25519
      </Snippet>
      {challenge !== null ? (
        <SignatureForm key={challenge} challenge={challenge} onDone={() => setChallenge(null)} onRestart={() => void start()} />
      ) : (
        <Button variant="secondary" className="self-start" disabled={busy} onClick={() => void start()}>
          Add without shl…
        </Button>
      )}
      {error !== null && <p role="alert" className="text-caption text-destructive">{error}</p>}
    </div>
  );
}

function SignatureForm({ challenge, onDone, onRestart }: {
  readonly challenge: string;
  readonly onDone: () => void;
  readonly onRestart: () => void;
}) {
  const form = useForm(addSigningKey, { initial: { title: "", challenge, signature: "" } });
  const title = useField(form.fields.title);
  const signature = useField(form.fields.signature);

  return (
    <form
      {...form.props}
      className="flex flex-col gap-2.5"
      onSubmit={(event) => {
        event.preventDefault();
        void form.submit().then((outcome) => {
          if (outcome.type === "success") onDone();
        });
      }}
    >
      {form.hidden}
      <HiddenFields fields={[form.fields.challenge]} />
      <p className="text-caption">Sign this with your key, within 15 minutes:</p>
      <Snippet prompt className="w-full">
        {`printf %s '${challenge}' | ssh-keygen -Y sign -n shelter-signing-key -f ~/.ssh/id_ed25519`}
      </Snippet>
      <Field>
        <label htmlFor={signature.id} className="text-caption font-semibold">
          Output
        </label>
        <Textarea
          {...signature.textarea({
            placeholder: "-----BEGIN SSH SIGNATURE-----",
            rows: 5,
            spellCheck: false,
            autoComplete: "off",
          })}
          className="font-mono text-caption"
        />
        <FieldIssues field={signature} />
      </Field>
      <Field>
        <label htmlFor={title.id} className="text-caption font-semibold">
          Title
        </label>
        <Input {...title.input({ placeholder: "e.g. laptop", maxLength: 100 })} />
        <FieldIssues field={title} />
      </Field>
      <FormErrors form={form} />
      <div className="flex justify-end gap-2">
        <Button type="button" variant="ghost" disabled={form.pending} onClick={onRestart}>New command</Button>
        <Button type="submit" disabled={form.pending}>Add key</Button>
      </div>
    </form>
  );
}

function RemoveSigningKeyButton({ id, title }: { readonly id: string; readonly title: string }) {
  const form = useForm(removeSigningKey, { key: id, initial: { id } });

  return (
    <form {...form.props} className="flex flex-col items-end gap-1">
      {form.hidden}
      <HiddenFields fields={[form.fields.id]} />
      <Button type="submit" variant="secondary" size="sm" disabled={form.pending} aria-label={`Remove ${title}`}>
        Remove
      </Button>
      <FormErrors form={form} />
    </form>
  );
}
