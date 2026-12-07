"use client";

import * as React from "react";
import { flushSync } from "react-dom";
import Cancel01Icon from "@hugeicons/core-free-icons/Cancel01Icon";
import FilterHorizontalIcon from "@hugeicons/core-free-icons/FilterHorizontalIcon";
import Search01Icon from "@hugeicons/core-free-icons/Search01Icon";
import { HugeiconsIcon } from "@hugeicons/react";
import { navigate } from "@treatjs/client";
import { Command as CommandPrimitive, defaultFilter } from "cmdk";
import { projectPaletteMatches, type PaletteMatch } from "$/work_item_search";

import { Button } from "@/components/ui/button";
import {
  Command,
  CommandDialog,
  CommandEmpty,
  CommandGroup,
  CommandInput,
  CommandItem,
  CommandList,
} from "@/components/ui/command";
import { DialogClose } from "@/components/ui/dialog";
import { Kbd } from "@/components/ui/kbd";
import { projectHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

import { PaletteContext } from "./palette-context";

/** A palette row: a link to follow, or a command to run. */
export type PaletteItem = {
  id: string;
  label: string;
  hint?: string;
} & ({ href: string } | { run: () => void });

export type PaletteGroup = {
  heading: string;
  items: readonly PaletteItem[];
  /** Whether the search bar of a list page offers its matching items too, under the list's own rows. */
  inLists?: boolean;
};

/** What the search bar of a list page filters: the list at `base`, by its `q` parameter. */
export type ListSearch = {
  /** What the list holds, in the plural: "issues". */
  noun: string;
  base: string;
  /** The applied `q`. */
  value: string;
  /** The list's other parameters, which a new query keeps. Empty values are left out; a list repeats its parameter. */
  fields: Record<string, string | string[]>;
  placeholder: string;
  maxLength: number;
};

const MATCH_PREFIX = "project-result:";

// Indexed hits may match a description, not their visible title. Keep them in server
// relevance order, below local commands, without applying cmdk's fuzzy filter a second time.
function projectFilter(value: string, input: string, keywords?: string[]) {
  if (value.startsWith(MATCH_PREFIX)) return 0.25;
  const score = defaultFilter(value, input, keywords);
  return score > 0 ? 0.5 + score / 2 : 0;
}

const LIST_APPLY = "list-apply";
const LIST_EVERYWHERE = "list-everywhere";

// cmdk orders rows by score: under a list's bar the filter row leads, the palette row trails,
// and the matching commands sit between.
function listFilter(value: string, input: string, keywords?: string[]) {
  if (value === LIST_APPLY) return 1;
  if (value === LIST_EVERYWHERE) return 0.01;
  const score = defaultFilter(value, input, keywords);
  return score > 0 ? 0.02 + score * 0.97 : 0;
}

type Lookup = { path: string; text: string; matches: PaletteMatch[] | null };

function usePalette() {
  const context = React.useContext(PaletteContext);
  if (context === null) throw new Error("the search controls render inside a CommandPaletteProvider");
  return context;
}

/** The issues and proposals of the project that match `input`, while `active`. */
function useProjectMatches(projectPath: string | undefined, input: string, active: boolean) {
  const [lookup, setLookup] = React.useState<Lookup | null>(null);
  const text = input.trim();
  const enabled = active && projectPath !== undefined && text.length >= 2;

  React.useEffect(() => {
    if (!enabled) return;
    let live = true;
    const timer = window.setTimeout(() => {
      void projectPaletteMatches(projectPath, text).then(
        (matches) => { if (live) setLookup({ path: projectPath, text, matches }); },
        () => { if (live) setLookup({ path: projectPath, text, matches: null }); },
      );
    }, 160);
    return () => {
      live = false;
      window.clearTimeout(timer);
    };
  }, [enabled, projectPath, text]);

  return enabled && lookup && lookup.path === projectPath && lookup.text === text
    ? { searching: false, matches: lookup.matches }
    : { searching: enabled, matches: [] };
}

/** The rows of the palette for `input`: the shell's groups, then the project's matching issues and proposals. `onRun` runs before a row. */
function PaletteResults({ input, active, onRun }: { input: string; active: boolean; onRun?: () => void }) {
  const palette = usePalette();
  const { groups, projectPath } = palette;
  const run = (item: PaletteItem) => {
    onRun?.();
    palette.run(item);
  };
  const { searching, matches } = useProjectMatches(projectPath, input, active);

  return (
    <>
      <CommandEmpty role="status">
        {searching ? "Searching issues and proposals…" : matches === null ? "Project search unavailable." : "Nothing matches."}
      </CommandEmpty>
      {groups.map((group) => (
        <CommandGroup key={group.heading} heading={group.heading}>
          {group.items.map((item) => <PaletteRow key={item.id} heading={group.heading} item={item} onSelect={run} />)}
        </CommandGroup>
      ))}
      {projectPath !== undefined && matches && matches.length > 0 && (
        <CommandGroup heading="Issues and proposals">
          {matches.map(({ kind, number, title }) => {
            const id = `${MATCH_PREFIX}${kind}:${number}`;
            const route = kind === "issue" ? "/issues/[number]" : "/proposals/[number]";
            const hint = `${kind === "issue" ? "Issue" : "Proposal"} #${number}`;
            return (
              <CommandItem key={id} value={id} onSelect={() => run({ id, label: title, href: projectHref(projectPath, route, { number }) })}>
                <span className="truncate">{title}</span>
                <span className="ms-auto shrink-0 ps-4 text-caption text-muted-foreground">{hint}</span>
              </CommandItem>
            );
          })}
        </CommandGroup>
      )}
    </>
  );
}

function PaletteRow({ heading, item, onSelect }: { heading: string; item: PaletteItem; onSelect: (item: PaletteItem) => void }) {
  return (
    <CommandItem value={`${heading} ${item.label} ${item.hint ?? ""}`} onSelect={() => onSelect(item)}>
      <span className="truncate">{item.label}</span>
      {item.hint !== undefined && <span className="ms-auto truncate ps-4 text-caption text-muted-foreground">{item.hint}</span>}
    </CommandItem>
  );
}

/**
 * The command palette of a shell. ⌘K or Ctrl+K opens it in the middle of the window, full screen on
 * phones. The search bar of a page shows the same rows anchored under itself, and the search button
 * of the phone header turns the header into that bar.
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
  const [phoneOpen, setPhoneOpen] = React.useState(false);
  const phoneInput = React.useRef<HTMLInputElement>(null);

  function changeOpen(next: boolean, text = "") {
    setOpen(next);
    setInput(text);
  }

  React.useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && !event.altKey && event.key.toLowerCase() === "k") {
        event.preventDefault();
        setOpen((value) => !value);
        setInput("");
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, []);

  const context = React.useMemo(() => ({
    open: (text = "") => {
      setOpen(true);
      setInput(text);
    },
    // Focus within the tap, or iOS keeps its keyboard down.
    openPhone: () => {
      flushSync(() => setPhoneOpen(true));
      phoneInput.current?.focus();
    },
    run: (item: PaletteItem) => {
      setOpen(false);
      setPhoneOpen(false);
      if ("href" in item) void navigate(item.href);
      else item.run();
    },
    placeholder,
    groups,
    projectPath,
  }), [placeholder, groups, projectPath]);

  return (
    <PaletteContext value={context}>
      {children}
      {phoneOpen && <PhoneSearch inputRef={phoneInput} onClose={() => setPhoneOpen(false)} />}
      <CommandDialog
        open={open}
        onOpenChange={(next) => changeOpen(next)}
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
          <PaletteResults input={input} active={open} />
        </CommandList>
      </CommandDialog>
    </PaletteContext>
  );
}

/** The outline of a search bar. It stays quiet on focus: the caret and the rows under it show where typing goes. */
const barClass = cn(
  "flex w-full items-center gap-3 rounded-lg border bg-background text-body",
  "hover:border-sand-400 focus-within:border-sand-400",
  "transition-[var(--theme-color-properties)] duration-base ease-out",
);
const barInputClass = "h-auto min-w-0 flex-1 bg-transparent text-body text-foreground outline-hidden placeholder:text-muted-foreground";
/** The root of a bar's `Command`: none of the palette's own box. */
const barRootClass = "h-auto overflow-visible rounded-none bg-transparent text-body text-foreground";
/** The rows under a bar. They appear in the fast token and leave at once, like the palette. */
const panelClass = cn(
  "rounded-lg border bg-popover text-label text-popover-foreground",
  "[animation:dogwoman-rise-in_var(--duration-fast)_var(--ease-out)_both]",
);

/** Whether `target` takes typed text, so a bare `/` belongs to it. */
function isEditable(target: EventTarget | null) {
  return target instanceof HTMLElement && (target.isContentEditable || target.closest("input, textarea, select, [contenteditable]") !== null);
}

/** `/` focuses the bar while it is shown. */
function useSlashFocus(inputRef: React.RefObject<HTMLInputElement | null>) {
  React.useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "/" || event.metaKey || event.ctrlKey || event.altKey || isEditable(event.target)) return;
      const input = inputRef.current;
      if (!input || input.getClientRects().length === 0) return;
      event.preventDefault();
      input.focus();
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [inputRef]);
}

/** Keeps the rows under a bar open while they are clicked, which would otherwise blur its input. */
const keepFocus = (event: React.MouseEvent) => event.preventDefault();

/**
 * The search bar of a page, under the header. A list page passes `list`: the bar then filters
 * that list. Any other page gets the palette's rows anchored under the bar, from `md` up; phones
 * search from the header.
 */
export function SearchArea({ className, list }: { className?: string; list?: ListSearch }) {
  return list ? <ListSearchBar className={className} list={list} /> : <PageSearchBar className={className} />;
}

function PageSearchBar({ className }: { className?: string }) {
  const { placeholder, projectPath } = usePalette();
  const inputRef = React.useRef<HTMLInputElement>(null);
  const [open, setOpen] = React.useState(false);
  const [input, setInput] = React.useState("");
  useSlashFocus(inputRef);

  function close() {
    setOpen(false);
    setInput("");
  }

  return (
    <Command
      label="Search"
      filter={projectPath === undefined ? undefined : projectFilter}
      className={cn(barRootClass, "relative hidden md:flex", className)}
      onBlur={(event) => { if (!event.currentTarget.contains(event.relatedTarget)) close(); }}
      onKeyDown={(event) => {
        if (event.key !== "Escape") return;
        event.preventDefault();
        close();
        inputRef.current?.blur();
      }}
    >
      <div className={cn(barClass, "p-4")}>
        <HugeiconsIcon icon={Search01Icon} strokeWidth={2} className="size-5 shrink-0 text-muted-foreground" />
        <CommandPrimitive.Input
          ref={inputRef}
          value={input}
          onValueChange={(next) => { setInput(next); setOpen(true); }}
          onFocus={() => setOpen(true)}
          placeholder={placeholder}
          aria-keyshortcuts="/"
          maxLength={projectPath === undefined ? undefined : 128}
          className={barInputClass}
        />
        <Kbd aria-hidden>{open ? "esc" : "/"}</Kbd>
      </div>
      {open && (
        <div onMouseDown={keepFocus} className={cn(panelClass, "absolute inset-x-0 top-full z-30 mt-1.5 shadow-floating")}>
          <CommandList>
            <PaletteResults input={input} active={open} onRun={() => { close(); inputRef.current?.blur(); }} />
          </CommandList>
        </div>
      )}
    </Command>
  );
}

/** The rows of the list under a list page's bar, by their `data-list-row` links, in page order. */
function listRows() {
  return Array.from(document.querySelectorAll<HTMLElement>("[data-list-row]")).filter((row) => row.getClientRects().length > 0);
}

/** ↑ and ↓ move between the rows of the list; ↑ from the first returns to the bar. */
function useListRows(inputRef: React.RefObject<HTMLInputElement | null>) {
  React.useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.key !== "ArrowDown" && event.key !== "ArrowUp") || event.metaKey || event.ctrlKey || event.altKey || event.shiftKey) return;
      if (!(event.target instanceof HTMLElement) || !event.target.matches("[data-list-row]")) return;
      const rows = listRows();
      const index = rows.indexOf(event.target);
      if (index < 0) return;
      event.preventDefault();
      if (event.key === "ArrowUp") (index === 0 ? inputRef.current : rows[index - 1])?.focus();
      else rows[Math.min(index + 1, rows.length - 1)].focus();
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [inputRef]);
}

/**
 * The bar of a list page. ↵ applies the query to the list and keeps its other filters; until then,
 * the rows under the bar offer the filter, the shell's matching commands, and the whole palette.
 * They float over the page, like the palette's rows under any other page's bar. ↓ past them, or
 * with nothing new typed, moves into the list. Without JavaScript it is a plain GET form.
 */
function ListSearchBar({ list, className }: { list: ListSearch; className?: string }) {
  const palette = usePalette();
  const root = React.useRef<HTMLDivElement>(null);
  const inputRef = React.useRef<HTMLInputElement>(null);
  const [synced, setSynced] = React.useState(list.value);
  const [applied, setApplied] = React.useState(list.value);
  const [input, setInput] = React.useState(list.value);
  const [focused, setFocused] = React.useState(false);
  if (synced !== list.value) {
    setSynced(list.value);
    setApplied(list.value);
    setInput(list.value);
  }
  useSlashFocus(inputRef);
  useListRows(inputRef);

  const query = input.trim();
  const open = focused && query !== applied.trim();
  const fields = Object.entries(list.fields).flatMap(([name, value]) => (typeof value === "string" ? [value] : value).filter(Boolean).map((item) => [name, item] as [string, string]));
  const commands = query ? palette.groups.filter((group) => group.inLists) : [];

  function apply() {
    const params = new URLSearchParams(fields);
    if (query) params.set("q", query);
    setApplied(query);
    setInput(query);
    // The runtime focuses the body after each commit; typing goes on in the bar, over the same place in the page.
    const input = inputRef.current;
    const refocus = input !== null && document.activeElement === input;
    void navigate(params.size ? `${list.base}?${params}` : list.base, { scroll: false }).then((committed) => {
      if (committed && refocus) input.focus({ preventScroll: true });
    });
  }

  function searchEverywhere() {
    setInput(applied);
    inputRef.current?.blur();
    palette.open(query);
  }

  function intoList() {
    const row = listRows()[0];
    row?.focus();
    return row !== undefined;
  }

  function onKeyDown(event: React.KeyboardEvent) {
    if (event.key === "Escape") {
      // Leave the bar as typed: Esc only closes the rows, by leaving the bar.
      event.preventDefault();
      inputRef.current?.blur();
    } else if (event.key === "ArrowDown" && !event.shiftKey) {
      const rows = root.current?.querySelectorAll("[cmdk-item]");
      const last = rows?.[rows.length - 1];
      if ((!open || last?.getAttribute("data-selected") === "true") && intoList()) event.preventDefault();
    }
  }

  return (
    <form action={list.base} method="get" role="search" onSubmit={(event) => { event.preventDefault(); apply(); }} className={cn("flex min-w-0 flex-col", className)}>
      {fields.map(([name, value]) => <input key={`${name}=${value}`} type="hidden" name={name} value={value} />)}
      <Command
        ref={root}
        label={`Filter ${list.noun}`}
        filter={listFilter}
        className={cn(barRootClass, "relative")}
        onFocus={() => setFocused(true)}
        onBlur={(event) => { if (!event.currentTarget.contains(event.relatedTarget)) setFocused(false); }}
        onKeyDown={onKeyDown}
      >
        <div className={cn(barClass, "px-3 py-2 md:p-4")}>
          <HugeiconsIcon icon={FilterHorizontalIcon} strokeWidth={2} className="size-4.5 shrink-0 text-muted-foreground md:size-5" />
          <CommandPrimitive.Input
            ref={inputRef}
            name="q"
            value={input}
            onValueChange={setInput}
            placeholder={list.placeholder}
            aria-keyshortcuts="/"
            maxLength={list.maxLength}
            enterKeyHint="search"
            className={barInputClass}
          />
          <Kbd aria-hidden className="max-md:hidden">{focused ? "esc" : "/"}</Kbd>
        </div>
        {open && (
          <div onMouseDown={keepFocus} className={cn(panelClass, "absolute inset-x-0 top-full z-30 mt-1.5 shadow-floating")}>
            <CommandList>
              <CommandGroup>
                <CommandItem value={LIST_APPLY} onSelect={apply}>
                  <HugeiconsIcon icon={FilterHorizontalIcon} strokeWidth={2} />
                  <span className="truncate">{query ? `Filter ${list.noun} by “${query}”` : `Show all ${list.noun}`}</span>
                  {fields.length > 0 && <span className="shrink-0 text-caption text-muted-foreground max-sm:hidden">keeps your other filters</span>}
                  <Kbd aria-hidden className="ms-auto">↵</Kbd>
                </CommandItem>
              </CommandGroup>
              {commands.map((group) => (
                <CommandGroup key={group.heading} heading={group.heading}>
                  {group.items.map((item) => <PaletteRow key={item.id} heading={group.heading} item={item} onSelect={palette.run} />)}
                </CommandGroup>
              ))}
              {query && (
                <CommandGroup>
                  <CommandItem value={LIST_EVERYWHERE} onSelect={searchEverywhere}>
                    <HugeiconsIcon icon={Search01Icon} strokeWidth={2} />
                    <span className="truncate">Search everywhere for “{query}”</span>
                  </CommandItem>
                </CommandGroup>
              )}
            </CommandList>
          </div>
        )}
      </Command>
    </form>
  );
}

/** The search of the phone header: the header row becomes the bar, and the palette's rows hang under it. */
function PhoneSearch({ inputRef, onClose }: { inputRef: React.RefObject<HTMLInputElement | null>; onClose: () => void }) {
  const { placeholder, projectPath } = usePalette();
  const [input, setInput] = React.useState("");

  return (
    <div className="md:hidden">
      <div aria-hidden onClick={onClose} className="fixed inset-0 z-40 bg-background/60 [animation:dogwoman-fade-in_var(--duration-fast)_var(--ease-out)_both]" />
      <Command
        label="Search"
        filter={projectPath === undefined ? undefined : projectFilter}
        className={cn(barRootClass, "fixed inset-x-0 top-0 z-50 gap-1.5 px-4 pt-4")}
        onKeyDown={(event) => {
          if (event.key !== "Escape") return;
          event.preventDefault();
          onClose();
        }}
      >
        <div className="flex items-center gap-2 bg-background">
          <div className={cn(barClass, "h-10 px-3")}>
            <HugeiconsIcon icon={Search01Icon} strokeWidth={2} className="size-4.5 shrink-0 text-muted-foreground" />
            <CommandPrimitive.Input
              ref={inputRef}
              value={input}
              onValueChange={setInput}
              placeholder={placeholder}
              maxLength={projectPath === undefined ? undefined : 128}
              enterKeyHint="go"
              className={barInputClass}
            />
          </div>
          <Button variant="ghost" onClick={onClose}>Cancel</Button>
        </div>
        <div className={cn(panelClass, "shadow-floating")}>
          <CommandList className="max-h-[calc(100dvh-6rem)]">
            <PaletteResults input={input} active />
          </CommandList>
        </div>
      </Command>
    </div>
  );
}

/** The search button of the phone header. */
export function SearchButton() {
  const { openPhone } = usePalette();

  return (
    <Button variant="secondary" size="icon-lg" aria-label="Search" onClick={openPhone}>
      <HugeiconsIcon icon={Search01Icon} strokeWidth={2} />
    </Button>
  );
}

/** A button that opens the palette, or nothing outside a shell, which has no palette. */
export function PaletteButton(props: Omit<React.ComponentProps<typeof Button>, "onClick">) {
  const context = React.useContext(PaletteContext);
  if (context === null) return null;
  return <Button aria-haspopup="dialog" onClick={() => context.open()} {...props} />;
}
