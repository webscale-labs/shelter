import type { ComponentProps, ReactNode } from "react";
import type { FieldView } from "@treatjs/react";
import { FieldIssues } from "@/components/field-issues";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { cn } from "@/lib/utils";

/**
 * An input with its `label` above it and a `hint` below it, for a form that keeps its values itself.
 * Beside a taller cell of a grid, its rows stretch unless the grid has `*:content-start`.
 */
export function TextField({ id, label, hint, onChange, ...input }: Omit<ComponentProps<"input">, "onChange"> & {
  id: string;
  label: string;
  hint?: string;
  onChange: (value: string) => void;
}) {
  return (
    <div className="grid gap-1">
      <Label htmlFor={id}>{label}</Label>
      <Input id={id} onChange={(event) => onChange(event.target.value)} {...input} />
      {hint && <p className="text-xs text-muted-foreground">{hint}</p>}
    </div>
  );
}

/** The input of a text `field` of a form action, with its `label` above it and its issues below it. */
export function TextFormField({ field, label, className, ...input }: {
  field: FieldView<"text">;
  label: ReactNode;
  className?: string;
  required?: boolean;
  maxLength: number;
}) {
  return (
    <label className={cn("flex min-w-0 flex-col gap-1.5 text-caption font-semibold", className)} htmlFor={field.id}>
      {label}
      <Input {...field.input(input)} className="font-normal" />
      <FieldIssues field={field} />
    </label>
  );
}

/** The field that filters the rows of a card, named `label`. */
export function FilterField({ label, value, onChange, placeholder }: {
  label: string;
  value: string;
  onChange: (value: string) => void;
  placeholder: string;
}) {
  return (
    <input type="search" aria-label={label} value={value} onChange={(event) => onChange(event.target.value)} placeholder={placeholder}
      className="h-7 w-full rounded-md border border-input bg-background px-2 text-caption text-foreground placeholder:text-muted-foreground focus-visible:outline-2 focus-visible:outline-ring" />
  );
}
