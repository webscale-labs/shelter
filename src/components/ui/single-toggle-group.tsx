"use client";

import type * as React from "react";

import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";

/**
 * A segmented choice of one of `options`, each a value and its label. Pressing the picked segment
 * again asks for no value; this ignores that, so one segment always stays picked.
 */
export function SingleToggleGroup<T extends string>({ options, value, onValueChange, label, size, className, itemClassName }: {
  options: readonly (readonly [T, React.ReactNode])[];
  /** `undefined` while nothing can be picked yet, such as before hydration. */
  value: T | undefined;
  onValueChange: (value: T) => void;
  label: string;
  size?: React.ComponentProps<typeof ToggleGroup>["size"];
  className?: string;
  itemClassName?: string;
}) {
  return (
    <ToggleGroup type="single" aria-label={label} value={value ?? ""} size={size} className={className}
      onValueChange={(next) => {
        const picked = options.find(([option]) => option === next);
        if (picked) onValueChange(picked[0]);
      }}>
      {options.map(([option, text]) => <ToggleGroupItem key={option} value={option} className={itemClassName}>{text}</ToggleGroupItem>)}
    </ToggleGroup>
  );
}
