"use client";

import { FormErrors, useForm } from "@treatjs/react";
import { setUpWiki } from "$/wiki";

import { HiddenFields } from "@/components/hidden-fields";
import { cloneCommand, useProjectAddress } from "@/components/shell/clone";
import { Button } from "@/components/ui/button";
import { Snippet } from "@/components/ui/snippet";
import { shellPath, shellWord } from "@/lib/commands";

/**
 * The button that sets up the wiki of the project at `path`, or adds the first page to one without
 * pages. Both are one action, which does what is missing.
 */
export function SetUpWiki({ path, label }: { path: string; label: string }) {
  const form = useForm(setUpWiki, { initial: { path } });
  return (
    <form {...form.props} className="flex flex-col items-center gap-2">
      {form.hidden}
      <HiddenFields fields={[form.fields.path]} />
      <Button type="submit" size="lg" disabled={form.pending} status={form.pending ? "loading" : undefined}>
        {label}
      </Button>
      <FormErrors form={form} className="text-caption text-destructive" />
    </form>
  );
}

/** The commands that push the first page of the wiki at `path` to its trunk, `bookmark`. */
export function FirstPageCommands({ path, bookmark }: { path: string; bookmark: string }) {
  const address = useProjectAddress(path);
  if (address === null) return null;
  const folder = (path.split("/").at(-1) ?? path).replace("+", "-");
  return (
    <Snippet
      prompt
      className="w-full text-start"
      lines={[
        cloneCommand(address),
        `cd ${shellPath(folder)}`,
        "echo '# Home' > README.md",
        "shl commit -m 'Add the first page'",
        `shl push --named ${shellWord(`${bookmark}=@-`)}`,
      ]}
    />
  );
}
