"use client";

import * as React from "react";
import { refresh, TreatServerError } from "@treatjs/vite/client";
import { FieldErrors, FormErrors, useField, useForm } from "@treatjs/vite/forms";
import { addSigningKey, removeSigningKey, type SigningKeySummary } from "$/signing_keys";
import { type ApiTokenSummary, type CreatedApiToken, createApiToken, revokeApiToken } from "$/tokens";
import { GitHubSignInForm } from "@/components/github-sign-in-form";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Field, FieldError } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Snippet } from "@/components/ui/snippet";
import { Textarea } from "@/components/ui/textarea";

const dateFormat = new Intl.DateTimeFormat("en", { dateStyle: "medium", timeZone: "UTC" });

function formatDate(value: string): string {
  return dateFormat.format(new Date(value));
}

/** Asks for a fresh sign-in, which comes back to `/settings/keys`. */
function ReauthNotice({ action }: { readonly action: string }) {
  return (
    <div className="flex flex-col gap-2.5 rounded-md border border-border bg-card-muted px-3 py-2.5">
      <p className="text-caption text-foreground">
        To {action}, sign in again: your last sign-in is too old for this.
      </p>
      <GitHubSignInForm next="/settings/keys" />
    </div>
  );
}

/** The signed-in user's API tokens: create one (shown once), list, and revoke. */
export function ApiTokensCard({ tokens }: { readonly tokens: ApiTokenSummary[] }) {
  const [name, setName] = React.useState("");
  const [created, setCreated] = React.useState<CreatedApiToken | null>(null);
  const [pending, setPending] = React.useState(false);
  const [error, setError] = React.useState<string | null>(null);
  const [reauth, setReauth] = React.useState(false);

  function create(event: React.FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!name.trim()) return;
    setPending(true);
    setError(null);
    createApiToken(name.trim())
      .then((token) => {
        setCreated(token);
        setName("");
        void refresh();
      })
      .catch((failure: unknown) => {
        if (failure instanceof TreatServerError && failure.code === "reauth-required") setReauth(true);
        else setError(failure instanceof Error ? failure.message : String(failure));
      })
      .finally(() => setPending(false));
  }

  return (
    <Card className="gap-3.5 p-4 lg:p-[18px]">
      <div>
        <h2 className="font-semibold">API tokens</h2>
        <p className="text-caption text-muted-foreground">
          Tokens let <code className="font-mono">shl</code>, <code className="font-mono">git</code>, and scripts act as
          you. Send one as <code className="font-mono">Authorization: Bearer &lt;token&gt;</code>, or as the password of
          Git’s HTTP sign-in. <code className="font-mono">shl auth login</code> creates one for you. Each lasts 90
          days.
        </p>
      </div>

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
        <ReauthNotice action="create a token" />
      ) : (
        <form onSubmit={create} className="flex flex-col gap-2 sm:flex-row">
          <Input
            aria-label="Token name"
            placeholder="Token name, e.g. laptop or CI"
            value={name}
            maxLength={100}
            onChange={(event) => setName(event.target.value)}
          />
          <Button type="submit" disabled={pending || !name.trim()} className="shrink-0">
            Create token
          </Button>
        </form>
      )}
      {error != null && (
        <p role="alert" className="text-caption text-destructive">
          {error}
        </p>
      )}

      {tokens.length === 0 ? (
        <p className="rounded-md border border-dashed px-3 py-6 text-center text-caption text-muted-foreground">
          No tokens yet.
        </p>
      ) : (
        <ul className="divide-y overflow-hidden rounded-md border">
          {tokens.map((token) => (
            <TokenRow key={token.key} token={token} />
          ))}
        </ul>
      )}
    </Card>
  );
}

function TokenRow({ token }: { readonly token: ApiTokenSummary }) {
  const [pending, setPending] = React.useState(false);
  const [error, setError] = React.useState<string | null>(null);

  function revoke() {
    setPending(true);
    setError(null);
    revokeApiToken(token.key)
      .then(() => void refresh())
      .catch((failure: unknown) => setError(failure instanceof Error ? failure.message : String(failure)))
      .finally(() => setPending(false));
  }

  return (
    <li className="flex flex-wrap items-center gap-x-3 gap-y-1.5 px-3.5 py-3">
      <div className="flex min-w-0 flex-1 flex-col gap-0.5">
        <span className="truncate text-label font-semibold">{token.name}</span>
        <span className="text-caption text-muted-foreground">
          Created {formatDate(token.createdAt)} · expires {formatDate(token.expiresAt)} ·{" "}
          <span className="font-mono">{token.key.slice(0, 12)}</span>
        </span>
        {error && (
          <span role="alert" className="text-caption text-destructive">
            {error}
          </span>
        )}
      </div>
      <Button variant="secondary" size="sm" disabled={pending} onClick={revoke} aria-label={`Revoke ${token.name}`}>
        Revoke
      </Button>
    </li>
  );
}

/**
 * The signed-in user's SSH signing keys: list, add, remove, and how to sign with jj. Adding a key
 * needs a fresh sign-in (`fresh`), like creating a token.
 */
export function SigningKeysCard({
  signingKeys,
  fresh,
}: {
  readonly signingKeys: SigningKeySummary[];
  readonly fresh: boolean;
}) {
  const form = useForm(addSigningKey, { initial: { title: "", publicKey: "" } });
  const title = useField(form.fields.title);
  const publicKey = useField(form.fields.publicKey);

  return (
    <Card className="gap-3.5 p-4 lg:p-[18px]">
      <div>
        <h2 className="font-semibold">Signing keys</h2>
        <p className="text-caption text-muted-foreground">
          Shelter verifies SSH-signed commits against these public keys and shows them as signed by you. Trunk rules
          that require signed changes count only verified signatures.
        </p>
      </div>

      {signingKeys.length === 0 ? (
        <p className="rounded-md border border-dashed px-3 py-6 text-center text-caption text-muted-foreground">
          No signing keys yet.
        </p>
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
                <span className="text-caption text-muted-foreground">Added {formatDate(key.createdAt)}</span>
              </div>
              <RemoveSigningKeyButton id={key.id} title={key.title} />
            </li>
          ))}
        </ul>
      )}

      {!fresh ? (
        <ReauthNotice action="add a signing key" />
      ) : (
      <form
        {...form.props}
        className="flex flex-col gap-2.5"
        onSubmit={(event) => {
          event.preventDefault();
          void form.submit().then((outcome) => {
            if (outcome.type === "success") form.reset({ title: "", publicKey: "" });
          });
        }}
      >
        {form.hidden}
        <h3 className="text-label font-semibold">Add a key</h3>
        <Field>
          <label htmlFor={title.id} className="text-caption font-semibold">
            Title
          </label>
          <Input {...title.input({ placeholder: "e.g. laptop", maxLength: 100 })} />
          <FieldError>{title.issues.length > 0 && <FieldErrors field={title} />}</FieldError>
        </Field>
        <Field>
          <label htmlFor={publicKey.id} className="text-caption font-semibold">
            Public key
          </label>
          <Textarea
            {...publicKey.textarea({
              placeholder: "ssh-ed25519 AAAA… you@example.com",
              rows: 3,
              spellCheck: false,
              autoComplete: "off",
            })}
            className="font-mono text-caption"
          />
          <FieldError>{publicKey.issues.length > 0 && <FieldErrors field={publicKey} />}</FieldError>
        </Field>
        <FormErrors form={form} />
        <Button type="submit" className="self-end" disabled={form.pending}>
          Add key
        </Button>
      </form>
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
        <p className="text-caption text-muted-foreground">Or register the key from your terminal:</p>
        <Snippet prompt className="w-full">
          shl key add ~/.ssh/id_ed25519.pub
        </Snippet>
      </div>
    </Card>
  );
}

function RemoveSigningKeyButton({ id, title }: { readonly id: string; readonly title: string }) {
  const form = useForm(removeSigningKey, { initial: { id } });
  const idField = useField(form.fields.id);

  return (
    <form {...form.props} className="flex flex-col items-end gap-1">
      {form.hidden}
      <input {...idField.input({ type: "hidden" })} />
      <Button type="submit" variant="secondary" size="sm" disabled={form.pending} aria-label={`Remove ${title}`}>
        Remove
      </Button>
      <FormErrors form={form} />
    </form>
  );
}
