import type { ComponentProps } from "react";
import { FieldErrors } from "@treatjs/react";
import { FieldError } from "@/components/ui/field";

type IssueField = ComponentProps<typeof FieldErrors>["field"];

/** A form field's validation issues, under the field. */
export function FieldIssues({ field }: { field: IssueField }) {
  return <FieldError>{field.issues.length > 0 && <FieldErrors field={field} />}</FieldError>;
}
