"use client";

import { useRef, useState } from "react";
import { navigate } from "@treatjs/client";
import { Button } from "@/components/ui/button";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { cn } from "@/lib/utils";

type FilterItem = { value: string; label: string };
type Filter = FilterItem & { name: string; items: FilterItem[] };

// On phones the first two filters share a row, and the typically longer sort stands on its own.
const filterLayout = "grid w-full min-w-0 max-w-full grid-cols-2 items-center gap-2 sm:flex sm:w-auto sm:flex-wrap";

export function optionalFilterItems(placeholder: string, selected: string, options: string[]): FilterItem[] {
  const values = selected && !options.includes(selected) ? [selected, ...options] : options;
  return [{ value: "", label: placeholder }, ...values.map((value) => ({ value, label: value }))];
}

export function ListFilters({ base, fields, filters }: { base: string; fields: Record<string, string>; filters: Filter[] }) {
  const form = useRef<HTMLFormElement>(null);
  const [pending, setPending] = useState<{ from: Filter[]; params: URLSearchParams } | null>(null);
  const shown = pending?.from === filters ? pending.params : null;
  const scope = Object.entries(fields).map(([name, value]) => value && <input type="hidden" key={name} name={name} value={value} />);

  function change(name: string, value: string | null) {
    if (value === null || !form.current) return;
    const data = new FormData(form.current);
    if (data.get(name) === value) return;
    // Base UI calls onValueChange before it updates its form input.
    data.set(name, value);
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
        {filters.map(({ name, label, value, items }) => {
          const selected = shown?.get(name) ?? value;
          const selectedLabel = items.find((item) => item.value === selected)?.label ?? selected;
          return (
            <Select<string> key={name} name={name} items={items} value={selected} onValueChange={(next) => change(name, next)}>
              <SelectTrigger aria-label={label} fit={{ label: selectedLabel }}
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
          {filters.map(({ name, label, value, items }) => (
            <select key={name} name={name} aria-label={label} defaultValue={value}
              className={cn("h-8 min-w-0 max-w-full truncate rounded-md border border-border bg-background px-2 text-caption text-foreground focus-ring max-sm:w-full",
                name === "sort" && "col-span-2")}>
              {items.map(({ value, label }) => <option key={value} value={value}>{label}</option>)}
            </select>
          ))}
          <Button size="sm" type="submit" variant="secondary" className="col-span-2">Apply filters</Button>
        </form>
      </noscript>
    </>
  );
}
