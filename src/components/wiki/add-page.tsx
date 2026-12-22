"use client";

import * as React from "react";
import Add01Icon from "@hugeicons/core-free-icons/Add01Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { navigate } from "@treatjs/client";

import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@/components/ui/dialog";
import { Field, FieldDescription, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { hasUrl, wikiEditHref } from "@/lib/project-route";

/**
 * Asks for the address of a new page, and opens its editor. `folder` is where the shown page is. The
 * server says which file the address gets, and refuses one that no page can have.
 */
export function AddPage({ path, version, folder }: { path: string; version: string; folder: string }) {
  const id = React.useId();
  const start = folder === "" ? "" : `${folder}/`;
  const [open, setOpen] = React.useState(false);
  const [text, setText] = React.useState(start);
  const address = addressOf(text);
  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        setOpen(next);
        if (next) setText(start);
      }}
    >
      <DialogTrigger render={<Button variant="ghost" size="sm" />}>
        <HugeiconsIcon icon={Add01Icon} strokeWidth={2} aria-hidden />
        Add page
      </DialogTrigger>
      <DialogContent>
        <form
          className="flex flex-col gap-4"
          onSubmit={(event) => {
            event.preventDefault();
            if (address === "" || !hasUrl(address)) return;
            setOpen(false);
            void navigate(wikiEditHref(path, version, address));
          }}
        >
          <DialogHeader>
            <DialogTitle>Add a page</DialogTitle>
            <DialogDescription>Nothing is saved until you have written it.</DialogDescription>
          </DialogHeader>
          <Field>
            <FieldLabel htmlFor={id}>Address</FieldLabel>
            <Input
              id={id}
              value={text}
              onChange={(event) => setText(event.target.value)}
              // The cursor goes after the folder.
              onFocus={(event) => event.target.setSelectionRange(text.length, text.length)}
              placeholder="guides/getting-started"
              aria-describedby={`${id}-hint`}
              aria-invalid={!hasUrl(address) || undefined}
              autoComplete="off"
              autoCapitalize="none"
              spellCheck={false}
              className="font-mono"
            />
            <FieldDescription id={`${id}-hint`} className="wrap-anywhere">
              {!hasUrl(address) ? (
                "A page or folder can’t have the name . or .., because no link could lead to it."
              ) : address === "" || address === folder ? (
                "A / puts the page into a folder."
              ) : (
                <>
                  Links reach it at <span className="font-mono">/{address}</span>.
                </>
              )}
            </FieldDescription>
          </Field>
          <DialogFooter>
            <DialogClose render={<Button variant="secondary" />}>Cancel</DialogClose>
            <Button type="submit" disabled={address === "" || !hasUrl(address)}>
              Write the page
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

/** The address that `text` means: a space becomes a `-`, as links have it, and `.md` is left out. */
function addressOf(text: string): string {
  const names = text.replace(/\.md\s*$/, "").split("/");
  return names
    .map((name) => name.trim().replace(/\s+/g, "-"))
    .filter(Boolean)
    .join("/");
}
