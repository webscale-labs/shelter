"use client";

import type * as React from "react";
import { type FieldHandle, type SubmitOutcome, useField } from "@treatjs/react";

type ValueHandle = FieldHandle<"text"> | FieldHandle<"number"> | FieldHandle<"choice", string>;

/** The fields of a form without a visible native control. */
type Hidden = { fields?: readonly ValueHandle[]; checks?: readonly FieldHandle<"boolean">[] };

/**
 * The form element of `form`, which `useForm` gives, with its `HiddenFields`. `onOutcome` gets what
 * each submission came to, unless `onSubmit` replaces the submission.
 */
export function ActionForm<Result>({ form, fields, checks, onOutcome, children, ...props }: Hidden & React.ComponentProps<"form"> & {
  form: { props: React.ComponentProps<"form">; hidden: React.ReactElement; submit: () => Promise<SubmitOutcome<Result>> };
  onOutcome?: (outcome: SubmitOutcome<Result>) => void;
}) {
  const submit = (event: React.FormEvent) => {
    event.preventDefault();
    void form.submit().then(onOutcome);
  };
  return (
    <form {...form.props} {...(onOutcome && { onSubmit: submit })} {...props}>
      {form.hidden}
      <HiddenFields fields={fields} checks={checks} />
      {children}
    </form>
  );
}

/**
 * Hidden inputs for the fields of a form without a visible native control, so a submission
 * without JavaScript sends them too. `checks` are boolean fields.
 */
export function HiddenFields({ fields = [], checks = [] }: Hidden) {
  return (
    <>
      {fields.map((field, index) => <HiddenInput key={index} field={field} />)}
      {checks.map((field, index) => <HiddenCheck key={index} field={field} />)}
    </>
  );
}

function HiddenInput({ field }: { field: ValueHandle }) {
  // Text, number, and choice fields share the `input` binder; `useField`'s overloads take one kind each.
  const view = useField(field as FieldHandle<"text">);
  return <input {...view.input({ type: "hidden" })} />;
}

function HiddenCheck({ field }: { field: FieldHandle<"boolean"> }) {
  const view = useField(field);
  return <input {...view.checkbox()} hidden />;
}
