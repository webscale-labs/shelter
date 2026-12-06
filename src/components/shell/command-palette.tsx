"use client";

import * as React from "react";
import Cancel01Icon from "@hugeicons/core-free-icons/Cancel01Icon";
import Search01Icon from "@hugeicons/core-free-icons/Search01Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { navigate } from "@treatjs/client";
import { defaultFilter } from "cmdk";
import { projectPaletteMatches, type PaletteMatch } from "$/work_item_search";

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
import { projectHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

import { PaletteContext } from "./palette-context";

/** A palette row: a link to follow, or a command to run. */
export type PaletteItem = {
  id: string;
  label: string;
  hint?: string;
} & ({ href: string } | { run: () => void });

export type PaletteGroup = { heading: string; items: readonly PaletteItem[] };

const MATCH_PREFIX = "project-result:";

// Indexed hits may match a description, not their visible title. Keep them in server
// relevance order, below local commands, without applying cmdk's fuzzy filter a second time.
function projectFilter(value: string, input: string, keywords?: string[]) {
  if (value.startsWith(MATCH_PREFIX)) return 0.25;
  const score = defaultFilter(value, input, keywords);
  return score > 0 ? 0.5 + score / 2 : 0;
}

type Lookup = { path: string; text: string; matches: PaletteMatch[] | null };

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
  projectPath,
  children,
}: {
  groups: readonly PaletteGroup[];
  placeholder: string;
  projectPath?: string;
  children: React.ReactNode;
}) {
  const [open, setOpen] = React.useState(false);
  const [input, setInput] = React.useState("");
  const [lookup, setLookup] = React.useState<Lookup | null>(null);
  const text = input.trim();
  const canSearch = projectPath !== undefined && text.length >= 2;
  const current = canSearch && lookup && lookup.path === projectPath && lookup.text === text ? lookup : null;

  function changeOpen(next: boolean) {
    setOpen(next);
    setInput("");
    setLookup(null);
  }

  React.useEffect(() => {
    if (!open || projectPath === undefined || text.length < 2) return;
    let active = true;
    const timer = window.setTimeout(() => {
      void projectPaletteMatches(projectPath, text).then(
        (matches) => { if (active) setLookup({ path: projectPath, text, matches }); },
        () => { if (active) setLookup({ path: projectPath, text, matches: null }); },
      );
    }, 160);
    return () => {
      active = false;
      window.clearTimeout(timer);
    };
  }, [open, projectPath, text]);

  React.useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && !event.altKey && event.key.toLowerCase() === "k") {
        event.preventDefault();
        setOpen((value) => !value);
        setInput("");
        setLookup(null);
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, []);

  const context = React.useMemo(() => ({ open: () => setOpen(true), placeholder }), [placeholder]);

  function select(item: PaletteItem) {
    changeOpen(false);
    if ("href" in item) void navigate(item.href);
    else item.run();
  }

  return (
    <PaletteContext value={context}>
      {children}
      <CommandDialog
        open={open}
        onOpenChange={changeOpen}
        filter={projectPath === undefined ? undefined : projectFilter}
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
        <CommandInput
          placeholder={placeholder}
          value={input}
          onValueChange={setInput}
          maxLength={projectPath === undefined ? undefined : 128}
        />
        <CommandList>
          <CommandEmpty role="status">
            {canSearch && !current ? "Searching issues and proposals…" : current?.matches === null ? "Project search unavailable." : "Nothing matches."}
          </CommandEmpty>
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
          {projectPath !== undefined && current?.matches && current.matches.length > 0 && (
            <CommandGroup heading="Issues and proposals">
              {current.matches.map(({ kind, number, title }) => {
                const id = `${MATCH_PREFIX}${kind}:${number}`;
                const route = kind === "issue" ? "/issues/[number]" : "/proposals/[number]";
                const hint = `${kind === "issue" ? "Issue" : "Proposal"} #${number}`;
                return (
                  <CommandItem key={id} value={id} onSelect={() => select({
                    id, label: title, href: projectHref(projectPath, route, { number }),
                  })}>
                    <span className="truncate">{title}</span>
                    <span className="ms-auto shrink-0 ps-4 text-caption text-muted-foreground">{hint}</span>
                  </CommandItem>
                );
              })}
            </CommandGroup>
          )}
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
