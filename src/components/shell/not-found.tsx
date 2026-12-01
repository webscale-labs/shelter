import PawPrintIcon from "@hugeicons/core-free-icons/PawPrintIcon";
import { HugeiconsIcon } from "@hugeicons/react";

import { Button } from "@/components/ui/button";

import { PaletteButton } from "./command-palette";

/**
 * The body of a not-found page: the 404, what went missing, a way back, and search. A shell
 * around it gives the header and the palette that Search opens.
 */
export function NotFoundView({
  title,
  description,
  action,
}: {
  title: string;
  description: string;
  /** The way back, as the primary button. */
  action: { label: string; href: string };
}) {
  return (
    <section
      aria-labelledby="not-found-title"
      className="flex flex-col items-center gap-3.5 px-4 pt-16 pb-24 text-center md:pt-24 md:pb-30"
    >
      <div
        aria-hidden
        className="flex size-24 items-center justify-center rounded-full border border-dashed bg-muted text-muted-foreground md:size-30"
      >
        <HugeiconsIcon icon={PawPrintIcon} strokeWidth={1.5} className="size-10 md:size-12" />
      </div>
      <p className="font-display text-title text-muted-foreground">404</p>
      <h1 id="not-found-title" className="font-display text-lead text-foreground">
        {title}
      </h1>
      <p className="max-w-130 text-label text-balance text-muted-foreground">{description}</p>
      <div className="flex flex-wrap justify-center gap-2 pt-2">
        <Button render={<a href={action.href} />}>{action.label}</Button>
        <PaletteButton variant="secondary">Search</PaletteButton>
      </div>
    </section>
  );
}
