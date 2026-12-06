"use client";

import * as React from "react";
import { Autocomplete } from "@base-ui/react/autocomplete";

import {
  ComboboxCollection,
  ComboboxContent,
  ComboboxEmpty,
  ComboboxGroup,
  ComboboxGroupLabel,
  ComboboxInput,
  ComboboxInputGroup,
  ComboboxItem,
  ComboboxList,
  ComboboxTrigger,
} from "@/components/ui/combobox";
import { isBareSymbol } from "@/lib/project-route";

/** The refs a revset field suggests: the project's bookmarks and tags, and its default bookmark. */
export type RevsetRefs = {
  bookmarks: readonly string[];
  tags: readonly string[];
  /** The default bookmark, which `trunk()` names. */
  trunk: string;
};

type Suggestion = { label: string; value: string };
type SuggestionGroup = { value: string; items: Suggestion[] };

/** A ref as a jj symbol: as it is when it is one, else quoted. */
function symbol(name: string): string {
  return isBareSymbol(name) ? name : JSON.stringify(name);
}

/**
 * A revset text field that suggests the project's bookmarks and tags, and takes any revset typed
 * into it. Enter submits the form around it with the field as `name`.
 *
 * With `line`, a ref stands for its history: picking `fix-x` writes `::fix-x`, and the default
 * bookmark writes `::trunk()`. Without it, a ref is one revision and is written as it is. With
 * `submitOnPick`, picking a ref also submits the form.
 */
export function RevsetField({
  name,
  label,
  defaultValue,
  placeholder,
  refs,
  line = false,
  submitOnPick = false,
  className,
}: {
  name: string;
  label: string;
  defaultValue: string;
  placeholder?: string;
  refs: RevsetRefs | null;
  line?: boolean;
  submitOnPick?: boolean;
  className?: string;
}) {
  const groups = React.useMemo<SuggestionGroup[]>(() => {
    if (!refs) return [];
    const value = (ref: string) => {
      if (!line) return symbol(ref);
      return ref === refs.trunk ? "::trunk()" : `::${symbol(ref)}`;
    };
    // The default bookmark comes first: it is the line most people want.
    const bookmarks = [...refs.bookmarks].sort((a, b) => Number(b === refs.trunk) - Number(a === refs.trunk));
    return [
      { value: "Bookmarks", items: bookmarks.map((ref) => ({ label: ref, value: value(ref) })) },
      { value: "Tags", items: refs.tags.map((ref) => ({ label: ref, value: value(ref) })) },
    ].filter((group) => group.items.length > 0);
  }, [refs, line]);

  // Until the text changes from what the page shows, the list offers every ref; after that, the
  // refs whose names or written forms hold the typed text.
  const filter = React.useCallback(
    (item: Suggestion, query: string) => {
      const typed = query.trim().toLowerCase();
      if (typed === "" || query === defaultValue) return true;
      return item.label.toLowerCase().includes(typed) || item.value.toLowerCase().includes(typed);
    },
    [defaultValue],
  );

  // Enter on a highlighted suggestion picks it; Enter on typed text submits the form, which the
  // autocomplete would otherwise keep from happening.
  const highlighted = React.useRef<Suggestion | undefined>(undefined);

  return (
    <Autocomplete.Root
      items={groups}
      defaultValue={defaultValue}
      itemToStringValue={(item: Suggestion) => item.value}
      filter={filter}
      openOnInputClick
      submitOnItemClick={submitOnPick}
      onItemHighlighted={(item: Suggestion | undefined) => {
        highlighted.current = item;
      }}
    >
      <ComboboxInputGroup className={className}>
        <ComboboxInput
          name={name}
          aria-label={label}
          placeholder={placeholder}
          autoComplete="off"
          autoCapitalize="none"
          spellCheck={false}
          className="ps-2.5 font-mono text-caption"
          onKeyDown={(event) => {
            if (event.key !== "Enter" || event.nativeEvent.isComposing || highlighted.current) return;
            event.preventDefault();
            event.currentTarget.form?.requestSubmit();
          }}
        />
        <ComboboxTrigger aria-label="Show bookmarks and tags" />
      </ComboboxInputGroup>
      <ComboboxContent>
        <ComboboxEmpty>
          {groups.length === 0 ? "No bookmarks or tags." : "No bookmark or tag matches."} Enter reads it as a revset.
        </ComboboxEmpty>
        <ComboboxList>
          {(group: SuggestionGroup) => (
            <ComboboxGroup key={group.value} items={group.items}>
              <ComboboxGroupLabel>{group.value}</ComboboxGroupLabel>
              <ComboboxCollection>
                {(item: Suggestion) => (
                  <ComboboxItem key={item.value} value={item}>
                    <span className="min-w-0 flex-1 truncate font-mono">{item.label}</span>
                    {item.value !== item.label && (
                      <span className="shrink-0 font-mono text-caption text-muted-foreground">{item.value}</span>
                    )}
                  </ComboboxItem>
                )}
              </ComboboxCollection>
            </ComboboxGroup>
          )}
        </ComboboxList>
      </ComboboxContent>
    </Autocomplete.Root>
  );
}
