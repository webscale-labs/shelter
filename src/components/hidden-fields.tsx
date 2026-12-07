"use client";

import { type FieldHandle, useField } from "@treatjs/react";

type ValueHandle = FieldHandle<"text"> | FieldHandle<"number"> | FieldHandle<"choice", string>;

/**
 * Hidden inputs for the fields of a form without a visible native control, so a submission
 * without JavaScript sends them too. `checks` are boolean fields.
 */
export function HiddenFields({ fields = [], checks = [] }: {
  fields?: readonly ValueHandle[];
  checks?: readonly FieldHandle<"boolean">[];
}) {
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
