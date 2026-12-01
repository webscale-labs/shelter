"use client";

import * as React from "react";
import Cancel01Icon from "@hugeicons/core-free-icons/Cancel01Icon";
import Search01Icon from "@hugeicons/core-free-icons/Search01Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { navigate } from "@treatjs/vite/client";

import { Button } from "@/components/ui/button";
import {
  CommandDialog,
  CommandEmpty,
  CommandGroup,
  CommandInput,
  CommandItem,
  CommandList,
} from "@/components/ui/command";
import { DialogClose } from "@/components/ui/dialog";
import { Kbd, KbdGroup } from "@/components/ui/kbd";
import { cn } from "@/lib/utils";

import { PaletteContext } from "./palette-context";

/** A palette row: a link to follow, or a command to run. */
export type PaletteItem = {
  id: string;
  label: string;
  hint?: string;
} & ({ href: string } | { run: () => void });

export type PaletteGroup = { heading: string; items: readonly PaletteItem[] };

function usePalette() {
  const context = React.useContext(PaletteContext);
  if (context === null) throw new Error("the search controls render inside a CommandPaletteProvider");
  return context;
}

/**
 * The command palette of a shell: ⌘K or Ctrl+K anywhere, the search area of a page, and the
 * search button of the phone header open it. It is full screen on phones.
 */
export function CommandPaletteProvider({
  groups,
  placeholder,
  children,
}: {
  groups: readonly PaletteGroup[];
  placeholder: string;
  children: React.ReactNode;
}) {
  const [open, setOpen] = React.useState(false);

  React.useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && !event.altKey && event.key.toLowerCase() === "k") {
        event.preventDefault();
        setOpen((value) => !value);
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, []);

  const context = React.useMemo(() => ({ open: () => setOpen(true), placeholder }), [placeholder]);

  function select(item: PaletteItem) {
    setOpen(false);
    if ("href" in item) void navigate(item.href);
    else item.run();
  }

  return (
    <PaletteContext value={context}>
      {children}
      <CommandDialog
        open={open}
        onOpenChange={setOpen}
        title="Command palette"
        description={placeholder}
        className={cn(
          "max-md:inset-0 max-md:h-dvh max-md:max-w-none max-md:translate-x-0 max-md:rounded-none max-md:border-0",
          "max-md:[&_[data-slot=command-list]]:max-h-none",
        )}
      >
        <div className="flex items-center justify-between gap-2 px-4 pt-4 pb-2 md:hidden">
          <span className="font-display text-tab text-foreground">Search</span>
          <DialogClose render={<Button variant="secondary" size="icon-lg" aria-label="Close" />}>
            <HugeiconsIcon icon={Cancel01Icon} strokeWidth={2} />
          </DialogClose>
        </div>
        <CommandInput placeholder={placeholder} />
        <CommandList>
          <CommandEmpty>Nothing matches.</CommandEmpty>
          {groups.map((group) => (
            <CommandGroup key={group.heading} heading={group.heading}>
              {group.items.map((item) => (
                <CommandItem
                  key={item.id}
                  value={`${group.heading} ${item.label} ${item.hint ?? ""}`}
                  onSelect={() => select(item)}
                >
                  <span className="truncate">{item.label}</span>
                  {item.hint !== undefined && (
                    <span className="ms-auto truncate ps-4 text-caption text-muted-foreground">
                      {item.hint}
                    </span>
                  )}
                </CommandItem>
              ))}
            </CommandGroup>
          ))}
        </CommandList>
      </CommandDialog>
    </PaletteContext>
  );
}

const subscribeNever = () => () => {};

/** Whether the browser runs on an Apple platform, where the palette shortcut is ⌘K. */
function useApplePlatform() {
  return React.useSyncExternalStore(
    subscribeNever,
    () => /Mac|iPhone|iPad/.test(navigator.platform),
    () => true,
  );
}

/** The search area of a page, under the header from `md` up. Phones search from the header. */
export function SearchArea({ className }: { className?: string }) {
  const { open, placeholder } = usePalette();
  const apple = useApplePlatform();

  return (
    <button
      type="button"
      onClick={open}
      aria-haspopup="dialog"
      className={cn(
        "hidden w-full items-center gap-3 rounded-lg border bg-background p-4 text-start text-body text-muted-foreground md:flex",
        "hover:border-sand-400 focus-ring outline-transparent focus-visible:outline-ring",
        "transition-[var(--theme-color-properties),outline-width,outline-offset] duration-base ease-out",
        className,
      )}
    >
      <HugeiconsIcon icon={Search01Icon} strokeWidth={2} className="size-5 shrink-0" />
      <span className="min-w-0 flex-1 truncate">{placeholder}</span>
      <KbdGroup>
        <Kbd>{apple ? "⌘" : "Ctrl"}</Kbd>
        <Kbd>K</Kbd>
      </KbdGroup>
    </button>
  );
}

/** The search button of the phone header. */
export function SearchButton() {
  const { open } = usePalette();

  return (
    <Button variant="secondary" size="icon-lg" aria-label="Search" aria-haspopup="dialog" onClick={open}>
      <HugeiconsIcon icon={Search01Icon} strokeWidth={2} />
    </Button>
  );
}

/** A button that opens the palette, or nothing outside a shell, which has no palette. */
export function PaletteButton(props: Omit<React.ComponentProps<typeof Button>, "onClick">) {
  const context = React.useContext(PaletteContext);
  if (context === null) return null;
  return <Button aria-haspopup="dialog" onClick={context.open} {...props} />;
}
