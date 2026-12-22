"use client";

import * as React from "react";
import Cancel01Icon from "@hugeicons/core-free-icons/Cancel01Icon";
import Menu01Icon from "@hugeicons/core-free-icons/Menu01Icon";
import { HugeiconsIcon } from "@hugeicons/react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Item,
  ItemChevron,
  ItemContent,
  ItemDescription,
  ItemMedia,
  ItemTitle,
} from "@/components/ui/item";
import { Sheet, SheetClose, SheetContent, SheetTitle, SheetTrigger } from "@/components/ui/sheet";

const CloseContext = React.createContext<() => void>(() => {});

/**
 * The ☰ menu of a phone header: a full-width sheet of sections. A row closes it while client
 * navigation follows the row's link.
 */
export function MenuSheet({ title, children }: { title: string; children: React.ReactNode }) {
  const [open, setOpen] = React.useState(false);
  const close = React.useCallback(() => setOpen(false), []);

  return (
    <Sheet open={open} onOpenChange={setOpen}>
      <SheetTrigger render={<Button variant="secondary" size="icon-lg" aria-label="Menu" data-account-menu />}>
        <HugeiconsIcon icon={Menu01Icon} strokeWidth={2} />
      </SheetTrigger>
      <SheetContent
        side="inline-end"
        showCloseButton={false}
        className="w-full gap-3.5 overflow-y-auto px-4 pt-4 pb-6 sm:max-w-sm"
      >
        <div className="flex items-center gap-2">
          <SheetTitle className="min-w-0 flex-1 truncate">{title}</SheetTitle>
          <SheetClose render={<Button variant="secondary" size="icon-lg" aria-label="Close" />}>
            <HugeiconsIcon icon={Cancel01Icon} strokeWidth={2} />
          </SheetClose>
        </div>
        <CloseContext value={close}>{children}</CloseContext>
      </SheetContent>
    </Sheet>
  );
}

export function MenuSheetSection({ label, children }: { label: string; children: React.ReactNode }) {
  const id = React.useId();
  return (
    <section aria-labelledby={id} className="flex flex-col">
      <h3 id={id} className="py-1.5 text-caption font-bold tracking-wide text-muted-foreground uppercase">
        {label}
      </h3>
      {children}
    </section>
  );
}

/** A row of a menu sheet: a link, or a button that runs `onSelect`. Either one closes the sheet. */
export function MenuSheetRow({
  title,
  description,
  count,
  media,
  ...target
}: {
  title: string;
  description?: string;
  count?: number;
  media?: React.ReactNode;
} & ({ href: string } | { onSelect: () => void })) {
  const close = React.useContext(CloseContext);

  return (
    <Item
      render={
        "href" in target ? (
          <a href={target.href} onClick={close} />
        ) : (
          <button
            type="button"
            onClick={() => {
              close();
              target.onSelect();
            }}
          />
        )
      }
      className="rounded-none border-0 border-b border-border px-0 py-3 text-start"
    >
      {media !== undefined && <ItemMedia variant="avatar">{media}</ItemMedia>}
      <ItemContent>
        <ItemTitle className="text-body font-normal">
          {title}
          {count !== undefined && (
            <Badge tone="neutral" size="sm" className="tabular-nums">
              {count}
            </Badge>
          )}
        </ItemTitle>
        {description !== undefined && <ItemDescription>{description}</ItemDescription>}
      </ItemContent>
      {"href" in target && <ItemChevron />}
    </Item>
  );
}
