"use client";

import * as React from "react";
import { toast } from "sonner";

import { Snippet } from "@/components/ui/snippet";
import { projectHref } from "@/lib/project-route";

const subscribeNever = () => () => {};

/**
 * This server's origin, such as `https://shelter.example`. The server renders no host, so it is
 * `null` until the page runs in the browser.
 */
export function useOrigin(): string | null {
  return React.useSyncExternalStore(
    subscribeNever,
    () => location.origin,
    () => null,
  );
}

/**
 * The URL of the project at `path` on this server, which `shl clone` and `git clone` take; `null`
 * until the page runs in the browser, so the menus that show it open only there.
 */
export function useProjectAddress(path: string): string | null {
  const origin = useOrigin();
  return origin === null ? null : `${origin}${projectHref(path)}`;
}

export function projectAddress(path: string): string {
  return `${location.origin}${projectHref(path)}`;
}

export function cloneCommand(address: string): string {
  return `shl clone ${address}`;
}

/** Copies `text` and confirms it with a toast. */
export function copyWithToast(text: string, message: string) {
  navigator.clipboard.writeText(text).then(
    () => toast.success(message),
    () => toast.error("Couldn't copy to the clipboard"),
  );
}

/** The body of the Clone popover: the CLI command and the project address, each copyable. */
export function CloneOptions({ path }: { path: string }) {
  const address = useProjectAddress(path);
  if (address === null) return null;

  return (
    <div className="flex flex-col">
      <div className="px-2 pt-1.5 pb-1 text-caption tracking-wide text-muted-foreground uppercase">
        Clone this project
      </div>
      <CloneOption title="Shelter CLI" value={cloneCommand(address)} prompt />
      <CloneOption title="Project address" value={address} />
    </div>
  );
}

function CloneOption({ title, value, prompt = false }: { title: string; value: string; prompt?: boolean }) {
  return (
    <div className="flex flex-col gap-1.5 px-2 py-1.5">
      <span className="text-label font-bold">{title}</span>
      <Snippet prompt={prompt} copyButton="text">
        {value}
      </Snippet>
    </div>
  );
}

/** The clone command of the phone ☰ sheet. */
export function CloneSnippet({ path }: { path: string }) {
  const address = useProjectAddress(path);
  if (address === null) return null;

  return (
    <div className="flex flex-col gap-1.5">
      <span className="text-caption font-bold">Clone</span>
      <Snippet prompt copyButton="text">
        {cloneCommand(address)}
      </Snippet>
    </div>
  );
}
