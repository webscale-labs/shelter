"use client";

import { FieldErrors, useField, useForm, FormErrors } from "@treatjs/react";
import { createProject } from "$/new_project";
import { useProjectAddress } from "@/components/shell/clone";
import { siteLinks } from "@/components/shell/links";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { FieldError } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Snippet } from "@/components/ui/snippet";

type IssueField = Parameters<typeof FieldErrors>[0]["field"];

function Issues({ field }: { field: IssueField }) {
  return <FieldError>{field.issues.length > 0 && <FieldErrors field={field} />}</FieldError>;
}

/** The New repository page: the form that creates a project under the viewer's name. */
export function NewProjectForm({ owner }: { owner: string }) {
  const form = useForm(createProject, {
    initial: { owner, name: "", description: "", trunk: true, flake: true, readme: false },
  });
  const ownerField = useField(form.fields.owner);
  const name = useField(form.fields.name);
  const description = useField(form.fields.description);
  const trunk = useField(form.fields.trunk);
  const flake = useField(form.fields.flake);
  const readme = useField(form.fields.readme);

  const projectName = name.value.trim() || "name";
  const path = `${ownerField.value}/${projectName}`;
  const address = useProjectAddress(path);

  const starters = [
    { field: trunk, label: "An empty repository with a trunk bookmark", needsTrunk: false },
    { field: flake, label: "A flake.nix with a checks template", needsTrunk: true },
    { field: readme, label: "A README.md", needsTrunk: true },
  ] as const;

  return (
    <>
      <h1 className="font-display text-lead">New repository</h1>

      <div className="flex flex-col items-start gap-4 max-sm:pb-16 lg:flex-row">
        <form {...form.props} className="w-full min-w-0 flex-1">
          {form.hidden}
          <input {...ownerField.input({ type: "hidden" })} />
          {/* Outside the labels, which would otherwise toggle them instead of the visible checkboxes. */}
          {starters.map(({ field }) => <input key={field.id} {...field.checkbox()} hidden />)}
          <Card className="gap-4 p-4 sm:p-5">
            <div className="flex items-end gap-2.5">
              <div className="flex w-[90px] shrink-0 flex-col gap-1.5 sm:w-[200px]">
                <label className="text-caption font-bold" htmlFor={`${ownerField.id}-trigger`}>Owner</label>
                <Select
                  value={ownerField.value}
                  onValueChange={(value) => {
                    if (value !== null) ownerField.set(value);
                  }}
                >
                  <SelectTrigger
                    id={`${ownerField.id}-trigger`}
                    aria-invalid={ownerField.issues.length > 0}
                    className="w-full min-w-0"
                  >
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent position="popper">
                    <SelectItem value={owner}>{owner}</SelectItem>
                  </SelectContent>
                </Select>
              </div>
              <span aria-hidden className="grid h-8 place-items-center text-label text-muted-foreground">/</span>
              <label className="flex min-w-0 flex-1 flex-col gap-1.5" htmlFor={name.id}>
                <span className="flex items-center gap-1.5">
                  <span className="text-caption font-bold">Name</span>
                  <span className="ms-auto min-w-0 truncate text-caption text-muted-foreground">
                    {address === null ? path : address.replace(/^[a-z]+:\/\//, "")}
                  </span>
                </span>
                <Input {...name.input({ autoComplete: "off", spellCheck: false, maxLength: 100, required: true })} placeholder="paws" />
              </label>
            </div>
            <Issues field={ownerField} />
            <Issues field={name} />

            <label className="flex flex-col gap-1.5" htmlFor={description.id}>
              <span className="text-caption font-bold">Description</span>
              <Input {...description.input({ maxLength: 2048 })} placeholder="A tiny CLI for adopting shelter dogs (optional)" />
            </label>
            <Issues field={description} />

            <fieldset className="flex flex-col gap-4">
              <legend className="mb-4 text-caption font-bold">Start with</legend>
              {starters.map(({ field, label, needsTrunk }) => (
                <label key={field.id} className="flex items-center gap-2 text-label has-data-disabled:text-muted-foreground">
                  <Checkbox
                    checked={field.value}
                    disabled={needsTrunk && !trunk.value}
                    onCheckedChange={(checked) => {
                      field.set(checked);
                      if (field === trunk && !checked) {
                        flake.set(false);
                        readme.set(false);
                      }
                    }}
                  />
                  {label}
                </label>
              ))}
            </fieldset>
            <Issues field={trunk} />

            <FormErrors form={form} />
            <div className="flex items-center justify-end gap-2 pt-1.5 max-sm:fixed max-sm:inset-x-0 max-sm:bottom-0 max-sm:z-10 max-sm:gap-2.5 max-sm:border-t max-sm:bg-card max-sm:px-4 max-sm:py-3">
              <Button variant="secondary" size="lg" className="max-sm:flex-1" render={<a href={siteLinks.home} />}>
                Cancel
              </Button>
              <Button type="submit" size="lg" className="max-sm:flex-1" disabled={form.pending}>
                Create repository
              </Button>
            </div>
          </Card>
        </form>

        <aside className="w-full shrink-0 lg:w-[300px]">
          <Card className="gap-2 p-3.5">
            <h2 className="text-label font-bold">Already have a jj repo?</h2>
            <Snippet prompt lines={[`cd ${projectName}`, `shl project create ${address ?? path}`, "shl push --all"]} />
            <p className="text-caption text-muted-foreground">
              Works with repos that aren’t git-colocated.
            </p>
          </Card>
        </aside>
      </div>
    </>
  );
}
