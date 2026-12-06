"use client";

import { FormErrors, useField, useForm } from "@treatjs/vite/forms";
import { TreatServerError } from "@treatjs/vite/client";
import { approveDevice, denyDevice } from "$/device";
import { Button } from "@/components/ui/button";

/** The text of a failed approval or denial, for the codes treat-auth gives. */
function decisionError(error: Error): string | undefined {
  if (!(error instanceof TreatServerError)) return undefined;
  switch (error.code) {
    case "reauth-required":
      return "Your sign-in is too old to approve a device. Reload this page and sign in again.";
    case "user-code-failed":
      return "This code is wrong, used, or expired. Run shl auth login again for a new one.";
    case "rate-limited":
      return "Too many attempts. Wait a minute, then try again.";
    default:
      return undefined;
  }
}

/** Approve and Deny for the pending device authorization of `userCode`. Each redirects to the result. */
export function DeviceDecisionForms({ userCode }: { readonly userCode: string }) {
  const approve = useForm(approveDevice, { initial: { userCode } });
  const deny = useForm(denyDevice, { initial: { userCode } });
  const approveCode = useField(approve.fields.userCode);
  const denyCode = useField(deny.fields.userCode);
  const pending = approve.pending || deny.pending;

  return (
    <div className="flex flex-col gap-3">
      <FormErrors form={approve} formatError={decisionError} />
      <FormErrors form={deny} formatError={decisionError} />
      <div className="flex flex-col-reverse gap-2 sm:flex-row sm:justify-end">
        <form {...deny.props}>
          {deny.hidden}
          <input {...denyCode.input({ type: "hidden" })} />
          <Button type="submit" variant="secondary" size="lg" className="w-full" disabled={pending}>
            Deny
          </Button>
        </form>
        <form {...approve.props}>
          {approve.hidden}
          <input {...approveCode.input({ type: "hidden" })} />
          <Button type="submit" variant="primary" size="lg" className="w-full" disabled={pending}>
            Approve
          </Button>
        </form>
      </div>
    </div>
  );
}
