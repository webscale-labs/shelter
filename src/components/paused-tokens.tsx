"use client";

import * as React from "react";
import { TreatServerError } from "@treatjs/client";
import { FormErrors, useForm } from "@treatjs/react";
import { type ApiTokenSummary, confirmPausedTokens, revokeApiToken } from "$/tokens";
import { ReauthNotice } from "@/components/account-keys";
import { ActionForm } from "@/components/action-form";
import { SettingsSection } from "@/components/settings-nav";
import { siteLinks } from "@/components/shell/links";
import { Time } from "@/components/time";
import { Button } from "@/components/ui/button";

/** The access tokens from before the server was restored, also those of `shl`, until their user confirms them. */
export function PausedTokensSection({ tokens }: { readonly tokens: ApiTokenSummary[] }) {
  const [reauth, setReauth] = React.useState(false);
  const onReauth = () => setReauth(true);
  return (
    <SettingsSection id="paused-tokens" title="Paused tokens" description={<>
      This server was restored from a backup. Confirm the tokens that you still use, also those of{" "}
      <code className="font-mono">shl</code>. Delete those that you revoked since, or don’t know.
    </>} action={tokens.length > 1 && !reauth && <Confirm token={null} onReauth={onReauth} />}>
      {reauth && <ReauthNotice action="confirm a token" next={siteLinks.pausedTokens} />}
      <ul className="divide-y overflow-hidden rounded-md border">
        {tokens.map((token) => (
          <li key={token.key} className="flex flex-wrap items-center gap-3 px-3.5 py-3">
            <div className="flex min-w-0 flex-1 basis-48 flex-col gap-0.5">
              <span className="wrap-anywhere text-label font-semibold">{token.name}</span>
              <span className="text-caption text-muted-foreground">
                Created <Time value={token.createdAt} format="date" />
                {" · expires "}<Time value={token.expiresAt} format="date" />
                {" · "}<span className="font-mono">{token.key.slice(0, 12)}</span>
              </span>
            </div>
            <div className="flex items-center gap-2">
              <Delete token={token} />
              {!reauth && <Confirm token={token} onReauth={onReauth} />}
            </div>
          </li>
        ))}
      </ul>
    </SettingsSection>
  );
}

/** Lets `token` work again, or all of them. */
function Confirm({ token, onReauth }: { readonly token: ApiTokenSummary | null; readonly onReauth: () => void }) {
  const key = token?.key ?? null;
  const form = useForm(confirmPausedTokens, { key: key ?? "all", initial: { key } });
  return (
    <ActionForm form={form} fields={key === null ? [] : [form.fields.key]} className="flex flex-col items-end gap-1"
      onOutcome={(outcome) => {
        if (outcome.type === "error" && outcome.error instanceof TreatServerError && outcome.error.code === "reauth-required") onReauth();
      }}>
      <Button type="submit" size="sm" variant={token === null ? "secondary" : undefined} disabled={form.pending}
        aria-label={token === null ? undefined : `Confirm ${token.name}`}>
        {token === null ? "Confirm all" : "Confirm"}
      </Button>
      <FormErrors form={form} />
    </ActionForm>
  );
}

function Delete({ token }: { readonly token: ApiTokenSummary }) {
  const form = useForm(revokeApiToken, { key: token.key, initial: { key: token.key } });
  return (
    <ActionForm form={form} fields={[form.fields.key]} className="flex flex-col items-end gap-1">
      <Button type="submit" size="sm" variant="secondary" disabled={form.pending} aria-label={`Delete ${token.name}`}>Delete</Button>
      <FormErrors form={form} />
    </ActionForm>
  );
}
