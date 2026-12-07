"use client";

import { useRef, useState } from "react";
import { navigate } from "@treatjs/client";
import { Button } from "@/components/ui/button";
import {
  Combobox,
  ComboboxChip,
  ComboboxChipLabel,
  ComboboxChipRemove,
  ComboboxChips,
  ComboboxContent,
  ComboboxEmpty,
  ComboboxInput,
  ComboboxInputGroup,
  ComboboxItem,
  ComboboxList,
  ComboboxTrigger,
  ComboboxValue,
} from "@/components/ui/combobox";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { cn } from "@/lib/utils";

type FilterItem = { value: string; label: string };
type SingleFilter = FilterItem & { name: string; items: FilterItem[]; multiple?: false };
/** A filter of several values at once, all of which a row must match. Its items are the values. */
type MultipleFilter = { name: string; label: string; values: string[]; items: string[]; multiple: true; placeholder: string; empty: string };
type Filter = SingleFilter | MultipleFilter;
/** The list's other parameters, kept by every change; a list gives a parameter several times. */
type Fields = Record<string, string | string[]>;

// On phones the first two filters share a row, and the typically longer sort stands on its own.
// Every control is 40px tall, as tall as the `lg` SectionNav that shares the row with them.
const filterLayout = "grid w-full min-w-0 max-w-full grid-cols-2 items-center gap-2 sm:flex sm:w-auto sm:flex-wrap";

export function optionalFilterItems(placeholder: string, selected: string, options: string[]): FilterItem[] {
  const values = selected && !options.includes(selected) ? [selected, ...options] : options;
  return [{ value: "", label: placeholder }, ...values.map((value) => ({ value, label: value }))];
}

function hiddenInputs(name: string, values: string | string[]) {
  return (typeof values === "string" ? [values] : values).filter(Boolean)
    .map((value) => <input type="hidden" key={`${name}=${value}`} name={name} value={value} />);
}

export function ListFilters({ base, fields, filters }: { base: string; fields: Fields; filters: Filter[] }) {
  const form = useRef<HTMLFormElement>(null);
  const [pending, setPending] = useState<{ from: Filter[]; params: URLSearchParams } | null>(null);
  const shown = pending?.from === filters ? pending.params : null;
  const scope = Object.entries(fields).flatMap(([name, value]) => hiddenInputs(name, value));

  function change(name: string, value: string | string[] | null) {
    if (value === null || !form.current) return;
    const data = new FormData(form.current);
    const current = data.getAll(name).map(String);
    const next = typeof value === "string" ? [value] : value;
    if (current.length === next.length && current.every((item, index) => item === next[index])) return;
    // Base UI calls onValueChange before it updates its form input.
    data.delete(name);
    for (const item of next) data.append(name, item);
    const params = new URLSearchParams(Array.from(data, ([key, value]) => [key, String(value)]));
    // Start the glide immediately, without holding open the transition that commits the list.
    const pick = { from: filters, params };
    setPending(pick);
    void navigate(`${base}?${params}`).then(() => setPending((current) => current === pick ? null : current));
  }

  return (
    <>
      <form ref={form} action={base} method="get" className={cn(filterLayout, "noscript:hidden")}>
        {scope}
        {filters.map((filter) => {
          if (filter.multiple) {
            const { name, label, items, placeholder, empty } = filter;
            const selected = shown ? shown.getAll(name) : filter.values;
            return (
              <Combobox<string, true> key={name} multiple items={items} value={selected} onValueChange={(next) => change(name, next)}>
                {hiddenInputs(name, selected)}
                <ComboboxInputGroup className="min-h-10 max-sm:w-full sm:w-64">
                  <ComboboxChips className="min-h-9.5 ps-1.5 [&_[data-slot=combobox-input]]:w-8">
                    <ComboboxValue>
                      {(values: string[]) => (
                        <>
                          {values.map((value) => (
                            <ComboboxChip key={value} aria-label={value}>
                              <ComboboxChipLabel>{value}</ComboboxChipLabel>
                              <ComboboxChipRemove aria-label={`Remove ${value}`} />
                            </ComboboxChip>
                          ))}
                          <ComboboxInput aria-label={label} placeholder={values.length ? "" : placeholder} />
                        </>
                      )}
                    </ComboboxValue>
                  </ComboboxChips>
                  <ComboboxTrigger aria-label={label} />
                </ComboboxInputGroup>
                <ComboboxContent>
                  <ComboboxEmpty>{empty}</ComboboxEmpty>
                  <ComboboxList>
                    {(item: string) => <ComboboxItem key={item} value={item}>{item}</ComboboxItem>}
                  </ComboboxList>
                </ComboboxContent>
              </Combobox>
            );
          }
          const { name, label, value, items } = filter;
          const selected = shown?.get(name) ?? value;
          const selectedLabel = items.find((item) => item.value === selected)?.label ?? selected;
          return (
            <Select<string> key={name} name={name} items={items} value={selected} onValueChange={(next) => change(name, next)}>
              <SelectTrigger size="lg" aria-label={label} fit={{ label: selectedLabel }}
                className={cn("max-sm:w-full *:data-[slot=select-value]:block", name === "sort" && "col-span-2")}>
                <SelectValue className="truncate" />
              </SelectTrigger>
              <SelectContent>
                {items.map(({ value, label }) => <SelectItem key={value} value={value}>{label}</SelectItem>)}
              </SelectContent>
            </Select>
          );
        })}
      </form>
      <noscript className="w-full sm:w-auto sm:max-w-full">
        <form action={base} method="get" className={filterLayout}>
          {scope}
          {filters.map((filter) => {
            const select = "min-w-0 max-w-full truncate rounded-md border border-border bg-background px-2 text-caption text-foreground focus-ring max-sm:w-full";
            return filter.multiple ? (
              <select key={filter.name} name={filter.name} aria-label={filter.label} multiple defaultValue={filter.values}
                className={cn(select, "py-1")}>
                {filter.items.map((item) => <option key={item}>{item}</option>)}
              </select>
            ) : (
              <select key={filter.name} name={filter.name} aria-label={filter.label} defaultValue={filter.value}
                className={cn(select, "h-10", filter.name === "sort" && "col-span-2")}>
                {filter.items.map(({ value, label }) => <option key={value} value={value}>{label}</option>)}
              </select>
            );
          })}
          <Button size="sm" type="submit" variant="secondary" className="col-span-2">Apply filters</Button>
        </form>
      </noscript>
    </>
  );
}
